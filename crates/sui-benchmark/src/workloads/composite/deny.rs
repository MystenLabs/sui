// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use mysten_common::assert_reachable;
use sui_types::base_types::{ObjectID, ObjectRef, SequenceNumber, SuiAddress};
use sui_types::transaction::{CallArg, ObjectArg};
use tokio::time::Instant;
use tracing::{debug, info};

use super::lifecycle::{
    Lifecycle, LifecycleCall, LifecycleStep, StepContext, find_object, pure, shared_mut,
};
use super::operations::{TEST_COIN_DENY, TEST_COIN_UNDENY};
use crate::workloads::payload::BatchedTransactionStatus;
use sui_types::SUI_DENY_LIST_OBJECT_ID;

/// Minimum time that the partner address stays denied before the undeny step, so that
/// TEST_COIN txs from both payloads run against the denial. It is longer than one epoch in the
/// Antithesis setup, so the denial usually also applies to received coins. The window is
/// measured in time, so batch latency under fault injection delays the undeny by about two
/// batch intervals instead of scaling the window. Simtests use shorter epochs and stop their
/// load within a few minutes, so they use a shorter window.
const DENIED_DURATION: Duration = if cfg!(msim) {
    Duration::from_secs(30)
} else {
    Duration::from_secs(150)
};

#[derive(Clone, Copy, Debug)]
pub(super) enum DenyStep {
    Deny,
    Undeny,
}

/// Toggles whether the partner address is denied for TEST_COIN while both payloads keep
/// sending TEST_COIN txs. A denial applies to tx inputs at once and to received coins from
/// the next epoch. Only the payload that holds the coin's `DenyCapV2` runs it.
#[derive(Debug)]
pub(super) struct DenyLifecycle {
    start_probability: f64,
    /// `None` while the cap's version is unknown, until it is read from the chain again.
    cap: Option<ObjectRef>,
    cap_id: ObjectID,
    /// The oldest cap version that a refresh may return: the last version this lifecycle knew,
    /// or the next one once a tx was rejected because that version was already consumed. An
    /// older version comes from a fullnode that has not caught up, and is ignored.
    min_cap_version: SequenceNumber,
    /// Set when a deny did not succeed, so that the lifecycle stays in progress and retries it.
    /// The deny and undeny calls are idempotent, so a retry after a deny that did commit is
    /// harmless.
    retry_deny: bool,
    deny_list_initial_shared_version: SequenceNumber,
    partner: SuiAddress,
    /// When the deny succeeded, while the address is denied.
    denied_at: Option<Instant>,
    /// Set by `next_step` once `DENIED_DURATION` has passed, so that `max_step_calls` and
    /// `next_step` agree within a batch even when the window ends between the two calls. The
    /// undeny goes out in the batch after the one that sets it.
    undeny_due: bool,
}

impl DenyLifecycle {
    pub fn new(
        start_probability: f64,
        cap: ObjectRef,
        deny_list_initial_shared_version: SequenceNumber,
        partner: SuiAddress,
    ) -> Self {
        Self {
            start_probability,
            cap: Some(cap),
            cap_id: cap.0,
            min_cap_version: cap.1,
            retry_deny: false,
            deny_list_initial_shared_version,
            partner,
            denied_at: None,
            undeny_due: false,
        }
    }

    fn waiting_while_denied(&self) -> bool {
        self.denied_at.is_some() && !self.undeny_due
    }
}

impl Lifecycle for DenyLifecycle {
    fn max_step_calls(&self) -> usize {
        if self.waiting_while_denied() { 0 } else { 1 }
    }

    /// Each step is one tx. While the cap is known, the lifecycle is in progress while the
    /// address is denied and while a failed deny waits to be retried.
    fn in_progress(&self) -> bool {
        (self.denied_at.is_some() || self.retry_deny) && self.cap.is_some()
    }

    fn start_probability(&self) -> f64 {
        if self.cap.is_some() {
            self.start_probability
        } else {
            0.0
        }
    }

    fn next_step(&mut self, _ctx: &StepContext) -> Vec<LifecycleCall> {
        if self.waiting_while_denied() {
            if self
                .denied_at
                .is_some_and(|denied_at| denied_at.elapsed() >= DENIED_DURATION)
            {
                self.undeny_due = true;
            }
            return vec![];
        }
        let cap = self
            .cap
            .expect("a deny step starts only while the cap is known");
        let (function, op, step) = if self.denied_at.is_some() {
            ("undeny", TEST_COIN_UNDENY, DenyStep::Undeny)
        } else {
            ("deny", TEST_COIN_DENY, DenyStep::Deny)
        };
        vec![LifecycleCall::move_call(
            "test_coin",
            function,
            vec![
                shared_mut(
                    SUI_DENY_LIST_OBJECT_ID,
                    self.deny_list_initial_shared_version,
                ),
                CallArg::Object(ObjectArg::ImmOrOwnedObject(cap)),
                pure(&self.partner),
            ],
            op,
            LifecycleStep::Deny(step),
        )]
    }

    fn object_to_refresh(&self) -> Option<ObjectID> {
        self.cap.is_none().then_some(self.cap_id)
    }

    fn refresh_object(&mut self, object: ObjectRef) {
        if self.cap.is_none() && object.0 == self.cap_id && object.1 >= self.min_cap_version {
            debug!(cap = ?object, "refreshed the TEST_COIN deny cap");
            self.cap = Some(object);
        }
    }

    /// A step stays pending until it succeeds.
    fn handle_result(&mut self, step: LifecycleStep, status: &BatchedTransactionStatus) {
        let LifecycleStep::Deny(step) = step else {
            unreachable!("step {step:?} routed to the deny lifecycle");
        };
        let Some(cap) = self.cap else {
            return;
        };
        if matches!(step, DenyStep::Deny) {
            self.retry_deny = true;
        }
        let BatchedTransactionStatus::Success { effects } = status else {
            // The bench driver can report a tx that did commit as any of the failure kinds,
            // for example after a timeout waiting for effects, so the cap version is unknown.
            debug!(
                ?step,
                ?status,
                "deny tx not confirmed, refreshing the deny cap"
            );
            // A rejection for the cap's version means a tx consumed it, so a re-read must
            // return a newer version.
            self.min_cap_version = if cap_version_consumed(status, cap) {
                cap.1.next()
            } else {
                cap.1
            };
            self.cap = None;
            return;
        };
        // The cap is an owned input, so every executed tx bumps its version.
        self.cap = find_object(effects, cap.0).map(|(obj_ref, _)| obj_ref);
        self.min_cap_version = self.cap.map_or(cap.1, |cap| cap.1);
        if !effects.is_ok() {
            return;
        }
        match step {
            DenyStep::Deny => {
                assert_reachable!("partner address denied for TEST_COIN");
                info!(partner = ?self.partner, "denied TEST_COIN partner address");
                self.denied_at = Some(Instant::now());
                self.undeny_due = false;
                self.retry_deny = false;
            }
            DenyStep::Undeny => {
                assert_reachable!("partner address undenied for TEST_COIN");
                info!(partner = ?self.partner, "undenied TEST_COIN partner address");
                self.denied_at = None;
                self.undeny_due = false;
            }
        }
    }
}

fn cap_version_consumed(status: &BatchedTransactionStatus, cap: ObjectRef) -> bool {
    let BatchedTransactionStatus::PermanentFailure { error } = status else {
        return false;
    };
    (error.contains("ObjectVersionUnavailableForConsumption")
        || error.contains("unavailable for consumption"))
        && error.contains(&cap.0.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sui_types::base_types::random_object_ref;

    #[tokio::test]
    async fn undeny_follows_the_denied_window() {
        let mut lifecycle = DenyLifecycle::new(
            0.05,
            random_object_ref(),
            SequenceNumber::from_u64(1),
            SuiAddress::random_for_testing_only(),
        );
        let ctx = StepContext {
            sender: SuiAddress::random_for_testing_only(),
            partner: SuiAddress::random_for_testing_only(),
        };
        assert!(!lifecycle.in_progress());
        assert_eq!(lifecycle.op_of_next_step(&ctx), Some(TEST_COIN_DENY));

        lifecycle.denied_at = Some(Instant::now());
        assert!(lifecycle.in_progress());
        assert_eq!(lifecycle.max_step_calls(), 0);
        assert!(lifecycle.next_step(&ctx).is_empty());
        assert!(!lifecycle.undeny_due);

        // The window ends after `max_step_calls` and before `next_step` in the same batch.
        assert_eq!(lifecycle.max_step_calls(), 0);
        lifecycle.denied_at = Some(Instant::now() - DENIED_DURATION);
        assert!(lifecycle.next_step(&ctx).is_empty());

        assert!(lifecycle.in_progress());
        assert_eq!(lifecycle.max_step_calls(), 1);
        assert_eq!(lifecycle.op_of_next_step(&ctx), Some(TEST_COIN_UNDENY));
    }

    #[tokio::test]
    async fn unconfirmed_steps_refresh_the_cap_and_retry() {
        let (cap_id, _, cap_digest) = random_object_ref();
        let cap = (cap_id, SequenceNumber::from_u64(5), cap_digest);
        let mut lifecycle = DenyLifecycle::new(
            0.05,
            cap,
            SequenceNumber::from_u64(1),
            SuiAddress::random_for_testing_only(),
        );
        let ctx = StepContext {
            sender: SuiAddress::random_for_testing_only(),
            partner: SuiAddress::random_for_testing_only(),
        };
        let refreshed = (cap.0, SequenceNumber::from_u64(7), cap.2);

        for status in [
            BatchedTransactionStatus::PermanentFailure {
                error: "timed out waiting for effects".to_string(),
            },
            BatchedTransactionStatus::UnknownRejection,
        ] {
            lifecycle.handle_result(LifecycleStep::Deny(DenyStep::Deny), &status);
            assert_eq!(lifecycle.object_to_refresh(), Some(cap.0));
            assert!(!lifecycle.in_progress());
            assert_eq!(lifecycle.start_probability(), 0.0);

            // A fullnode that lags behind the last known cap version returns an older one.
            lifecycle.refresh_object((cap.0, SequenceNumber::from_u64(4), cap.2));
            assert_eq!(lifecycle.object_to_refresh(), Some(cap.0));

            lifecycle.refresh_object(refreshed);
            assert_eq!(lifecycle.object_to_refresh(), None);
            assert!(lifecycle.in_progress());
            assert_eq!(lifecycle.op_of_next_step(&ctx), Some(TEST_COIN_DENY));
        }

        // A retry on the re-read cap is rejected because that version was already consumed,
        // so a re-read of the same version is ignored.
        lifecycle.handle_result(
            LifecycleStep::Deny(DenyStep::Deny),
            &BatchedTransactionStatus::PermanentFailure {
                error: format!(
                    "ObjectVersionUnavailableForConsumption {{ provided_obj_ref: ({}, {:?}) }}",
                    refreshed.0, refreshed.1
                ),
            },
        );
        lifecycle.refresh_object(refreshed);
        assert_eq!(lifecycle.object_to_refresh(), Some(cap.0));
        let refreshed = (cap.0, refreshed.1.next(), cap.2);
        lifecycle.refresh_object(refreshed);
        assert_eq!(lifecycle.object_to_refresh(), None);

        lifecycle.retry_deny = false;
        lifecycle.denied_at = Some(Instant::now() - DENIED_DURATION);
        lifecycle.undeny_due = true;
        lifecycle.handle_result(
            LifecycleStep::Deny(DenyStep::Undeny),
            &BatchedTransactionStatus::UnknownRejection,
        );
        assert!(!lifecycle.in_progress());
        lifecycle.refresh_object(refreshed);
        assert!(lifecycle.in_progress());
        assert_eq!(lifecycle.op_of_next_step(&ctx), Some(TEST_COIN_UNDENY));
    }

    impl DenyLifecycle {
        fn op_of_next_step(&mut self, ctx: &StepContext) -> Option<&'static str> {
            let calls = self.next_step(ctx);
            assert!(calls.len() <= 1);
            calls.first().map(|call| call.op)
        }
    }
}
