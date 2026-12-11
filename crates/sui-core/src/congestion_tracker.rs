// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use moka::ops::compute::Op;
use moka::sync::Cache;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use sui_types::base_types::ObjectID;
use sui_types::effects::{InputConsensusObject, TransactionEffectsAPI};
use sui_types::execution_status::CongestedObjects;
use sui_types::messages_checkpoint::{CheckpointTimestamp, VerifiedCheckpoint};
use sui_types::transaction::{TransactionData, TransactionDataAPI};

use crate::transaction_outputs::TransactionOutputs;
#[derive(Clone, Copy, Debug)]
pub struct CongestionInfo {
    pub last_cancellation_time: CheckpointTimestamp,

    pub highest_cancelled_gas_price: u64,

    pub last_success_time: Option<CheckpointTimestamp>,
    pub lowest_executed_gas_price: Option<u64>,
}

impl CongestionInfo {
    /// Update the congestion info with the latest congestion info from a new checkpoint
    fn update_for_new_checkpoint(&mut self, new: &CongestionInfo) {
        // If there are more recent cancellations, we need to know the latest highest
        // cancelled price
        if new.last_cancellation_time > self.last_cancellation_time {
            self.last_cancellation_time = new.last_cancellation_time;
            self.highest_cancelled_gas_price = new.highest_cancelled_gas_price;
        }
        // If there are more recent successful transactions, we need to know the latest lowest
        // executed price
        if new.last_success_time > self.last_success_time {
            self.last_success_time = new.last_success_time;
            self.lowest_executed_gas_price = new.lowest_executed_gas_price;
        }
    }

    fn update_cancellation_gas_price(&mut self, gas_price: u64) {
        self.highest_cancelled_gas_price =
            std::cmp::max(self.highest_cancelled_gas_price, gas_price);
    }

    fn update_for_success(&mut self, now: CheckpointTimestamp, gas_price: u64) {
        self.last_success_time = Some(now);
        self.lowest_executed_gas_price = Some(match self.lowest_executed_gas_price {
            Some(current_min) => std::cmp::min(current_min, gas_price),
            None => gas_price,
        });
    }
}

pub struct CongestionTracker {
    pub congestion_clearing_prices: Cache<ObjectID, CongestionInfo>,
}

impl Default for CongestionTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CongestionTracker {
    pub fn new() -> Self {
        Self {
            congestion_clearing_prices: Cache::new(10_000),
        }
    }

    /// Updates congestion clearing prices from a checkpoint's committed transaction outputs.
    ///
    /// Callers must invoke this in checkpoint sequence order after the checkpoint's outputs are
    /// committed so `SimulateTransaction` does not observe congestion prices ahead of the
    /// committed checkpoint watermark and clearing events see all prior checkpoints' state.
    pub fn process_checkpoint_outputs(
        &self,
        checkpoint: &VerifiedCheckpoint,
        outputs: &[Arc<TransactionOutputs>],
    ) {
        let mut congestion_events = Vec::with_capacity(outputs.len());
        let mut cleared_events = Vec::with_capacity(outputs.len());

        for tx_outputs in outputs {
            let gas_price = tx_outputs.transaction.transaction_data().gas_price();
            if let Some(CongestedObjects(congested_objects)) =
                tx_outputs.effects.status().get_congested_objects()
            {
                congestion_events.push((gas_price, congested_objects.clone()));
            } else {
                cleared_events.push((
                    gas_price,
                    tx_outputs
                        .effects
                        .accessed_consensus_objects()
                        .into_iter()
                        .filter_map(|object| match object {
                            InputConsensusObject::Mutate((id, _, _)) => Some(id),
                            InputConsensusObject::Cancelled(_, _)
                            | InputConsensusObject::ReadOnly(_)
                            | InputConsensusObject::ReadConsensusStreamEnded(_, _)
                            | InputConsensusObject::MutateConsensusStreamEnded(_, _) => None,
                        })
                        .collect::<Vec<_>>(),
                ));
            }
        }

        self.process_per_checkpoint_events(
            checkpoint.timestamp_ms,
            &congestion_events,
            &cleared_events,
        );
    }

    /// For all the mutable shared inputs, get the highest minimum clearing price (if any exists)
    /// and the lowest maximum cancelled price.
    pub fn get_suggested_gas_prices(&self, transaction: &TransactionData) -> Option<u64> {
        self.get_suggested_gas_price_for_objects(
            transaction
                .shared_input_objects()
                .into_iter()
                .filter(|id| id.is_accessed_exclusively())
                .map(|id| id.id),
        )
    }
}

impl CongestionTracker {
    fn process_per_checkpoint_events(
        &self,
        now: CheckpointTimestamp,
        congestion_events: &[(u64, Vec<ObjectID>)],
        cleared_events: &[(u64, Vec<ObjectID>)],
    ) {
        let congestion_info_map =
            self.compute_per_checkpoint_congestion_info(now, congestion_events, cleared_events);
        self.process_checkpoint_congestion(congestion_info_map);
    }

    fn get_suggested_gas_price_for_objects(
        &self,
        objects: impl Iterator<Item = ObjectID>,
    ) -> Option<u64> {
        let mut clearing_price = None;
        for object_id in objects {
            if let Some(info) = self.get_congestion_info(object_id) {
                let clearing_price_for_object = match info
                    .last_success_time
                    .cmp(&Some(info.last_cancellation_time))
                {
                    std::cmp::Ordering::Greater => {
                        // there were no cancellations in the most recent checkpoint,
                        // so the object is probably not congested any more
                        None
                    }
                    std::cmp::Ordering::Less => {
                        // there were no successes in the most recent checkpoint. This should be a rare case,
                        // but we know we will have to bid at least as much as the highest cancelled price.
                        Some(info.highest_cancelled_gas_price)
                    }
                    std::cmp::Ordering::Equal => {
                        // there were both successes and cancellations.
                        info.lowest_executed_gas_price
                    }
                };
                clearing_price = std::cmp::max(clearing_price, clearing_price_for_object);
            }
        }
        clearing_price
    }

    fn compute_per_checkpoint_congestion_info(
        &self,
        now: CheckpointTimestamp,
        congestion_events: &[(u64, Vec<ObjectID>)],
        cleared_events: &[(u64, Vec<ObjectID>)],
    ) -> HashMap<ObjectID, CongestionInfo> {
        let mut congestion_info_map: HashMap<ObjectID, CongestionInfo> = HashMap::new();

        for (gas_price, objects) in congestion_events {
            for object in objects {
                match congestion_info_map.entry(*object) {
                    Entry::Occupied(entry) => {
                        entry.into_mut().update_cancellation_gas_price(*gas_price);
                    }
                    Entry::Vacant(entry) => {
                        let info = CongestionInfo {
                            last_cancellation_time: now,
                            highest_cancelled_gas_price: *gas_price,
                            last_success_time: None,
                            lowest_executed_gas_price: None,
                        };

                        entry.insert(info);
                    }
                }
            }
        }

        for (gas_price, objects) in cleared_events {
            for object in objects {
                // We only record clearing prices if the object has observed cancellations recently
                match congestion_info_map.entry(*object) {
                    Entry::Occupied(entry) => {
                        entry.into_mut().update_for_success(now, *gas_price);
                    }
                    Entry::Vacant(entry) => {
                        if let Some(prev) = self.get_congestion_info(*object) {
                            let info = CongestionInfo {
                                last_cancellation_time: prev.last_cancellation_time,
                                highest_cancelled_gas_price: prev.highest_cancelled_gas_price,
                                last_success_time: Some(now),
                                lowest_executed_gas_price: Some(*gas_price),
                            };
                            entry.insert(info);
                        }
                    }
                }
            }
        }

        congestion_info_map
    }

    fn process_checkpoint_congestion(
        &self,
        congestion_info_map: HashMap<ObjectID, CongestionInfo>,
    ) {
        for (object_id, info) in congestion_info_map {
            self.congestion_clearing_prices
                .entry(object_id)
                .and_compute_with(|maybe_entry| {
                    if let Some(e) = maybe_entry {
                        let mut e = e.into_value();
                        e.update_for_new_checkpoint(&info);
                        Op::Put(e)
                    } else {
                        Op::Put(info)
                    }
                });
        }
    }

    fn get_congestion_info(&self, object_id: ObjectID) -> Option<CongestionInfo> {
        self.congestion_clearing_prices.get(&object_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_process_events_new_congestion() {
        let tracker = CongestionTracker::new();
        let obj1 = ObjectID::random();
        let obj2 = ObjectID::random();
        let now = 1000;

        tracker.process_per_checkpoint_events(now, &[(100, vec![obj1]), (200, vec![obj2])], &[]);

        assert_eq!(
            tracker.get_suggested_gas_price_for_objects(vec![obj1].into_iter()),
            Some(100)
        );
        assert_eq!(
            tracker.get_suggested_gas_price_for_objects(vec![obj2].into_iter()),
            Some(200)
        );
    }

    #[test]
    fn test_process_events_congestion_then_success() {
        let tracker = CongestionTracker::new();
        let obj = ObjectID::random();

        // Cancellations only, no successes. Highest cancelled price is used.
        tracker.process_per_checkpoint_events(1000, &[(100, vec![obj]), (75, vec![obj])], &[]);
        assert_eq!(
            tracker.get_suggested_gas_price_for_objects(vec![obj].into_iter()),
            Some(100)
        );

        // No cancellations in last checkpoint, so no congestion
        tracker.process_per_checkpoint_events(2000, &[], &[(150, vec![obj])]);
        assert_eq!(
            tracker.get_suggested_gas_price_for_objects(vec![obj].into_iter()),
            None,
        );

        // next checkpoint has cancellations and successes, so the lowest success price is used.
        tracker.process_per_checkpoint_events(
            3000,
            &[(100, vec![obj])],
            &[(175, vec![obj]), (125, vec![obj])],
        );
        assert_eq!(
            tracker.get_suggested_gas_price_for_objects(vec![obj].into_iter()),
            Some(125)
        );
    }

    #[test]
    fn test_get_suggested_gas_price_multiple_objects() {
        let tracker = CongestionTracker::new();
        let obj1 = ObjectID::random();
        let obj2 = ObjectID::random();

        // Process different congestion events
        tracker.process_per_checkpoint_events(1000, &[(100, vec![obj1]), (200, vec![obj2])], &[]);

        // Should suggest highest congestion price
        assert_eq!(
            tracker.get_suggested_gas_price_for_objects(vec![obj1, obj2].into_iter()),
            Some(200)
        );

        // Process different congestion events
        tracker.process_per_checkpoint_events(
            2000,
            &[(100, vec![obj1]), (200, vec![obj2])],
            &[(100, vec![obj1]), (150, vec![obj2])],
        );
        // Should suggest the highest lowest success price
        assert_eq!(
            tracker.get_suggested_gas_price_for_objects(vec![obj1, obj2].into_iter()),
            Some(150)
        );
    }

    #[test]
    fn test_process_checkpoint_outputs_clears_congestion_in_next_checkpoint() {
        use sui_types::base_types::{ObjectDigest, SequenceNumber, SuiAddress};
        use sui_types::crypto::AuthorityStrongQuorumSignInfo;
        use sui_types::effects::{TestEffectsBuilder, TransactionEvents};
        use sui_types::execution_status::{ExecutionErrorKind, ExecutionFailure, ExecutionStatus};
        use sui_types::messages_checkpoint::{
            CertifiedCheckpointSummary, CheckpointContents, CheckpointSummary,
        };
        use sui_types::transaction::{
            CallArg, Command, ObjectArg, ProgrammableTransaction, SharedObjectMutability,
            TransactionData, VerifiedTransaction,
        };

        let make_checkpoint = |seq: u64, timestamp_ms: u64| {
            let summary = CheckpointSummary::new(
                &sui_protocol_config::ProtocolConfig::get_for_max_version_UNSAFE(),
                0,
                seq,
                0,
                &CheckpointContents::new_with_digests_only_for_tests(vec![]),
                None,
                Default::default(),
                None,
                timestamp_ms,
                vec![],
                vec![],
            );
            VerifiedCheckpoint::new_unchecked(CertifiedCheckpointSummary::new_from_data_and_sig(
                summary,
                AuthorityStrongQuorumSignInfo {
                    epoch: 0,
                    signature: Default::default(),
                    signers_map: Default::default(),
                },
            ))
        };

        let make_output = |gas_price: u64, status: ExecutionStatus, obj: ObjectID| {
            let tx = VerifiedTransaction::new_unchecked(
                sui_types::transaction::Transaction::from_data_and_signer(
                    TransactionData::new_programmable(
                        SuiAddress::ZERO,
                        vec![(
                            ObjectID::random(),
                            SequenceNumber::from_u64(1),
                            ObjectDigest::MIN,
                        )],
                        ProgrammableTransaction {
                            inputs: vec![CallArg::Object(ObjectArg::SharedObject {
                                id: obj,
                                initial_shared_version: SequenceNumber::from_u64(1),
                                mutability: SharedObjectMutability::Mutable,
                            })],
                            commands: Vec::<Command>::new(),
                        },
                        10_000,
                        gas_price,
                    ),
                    vec![],
                ),
            );
            let effects = TestEffectsBuilder::new(tx.data())
                .with_status(status)
                .build();
            Arc::new(TransactionOutputs {
                transaction: Arc::new(tx),
                effects,
                events: TransactionEvents::default(),
                unchanged_loaded_runtime_objects: vec![],
                accumulator_events: parking_lot::Mutex::new(None),
                markers: vec![],
                wrapped: vec![],
                deleted: vec![],
                written: Default::default(),
            })
        };
        let tracker = CongestionTracker::new();
        let obj = ObjectID::random();

        // Checkpoint 1 cancels a transaction due to congestion on a fresh object.
        let cp1 = make_checkpoint(1, 1000);
        let cancelled = make_output(
            250,
            ExecutionStatus::Failure(ExecutionFailure {
                error: ExecutionErrorKind::ExecutionCancelledDueToSharedObjectCongestion {
                    congested_objects: CongestedObjects(vec![obj]),
                },
                command: None,
            }),
            obj,
        );
        tracker.process_checkpoint_outputs(&cp1, &[cancelled]);
        assert_eq!(
            tracker.get_suggested_gas_price_for_objects(std::iter::once(obj)),
            Some(250)
        );

        // Checkpoint 2 mutates `obj` without cancellation; processing sequentially after cp1 clears
        // the congestion suggestion.
        let cp2 = make_checkpoint(2, 2000);
        let succeeded = make_output(300, ExecutionStatus::Success, obj);
        tracker.process_checkpoint_outputs(&cp2, &[succeeded]);
        assert_eq!(
            tracker.get_suggested_gas_price_for_objects(std::iter::once(obj)),
            None
        );
    }
}
