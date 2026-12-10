// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Runtime manager for the `TransactionDenyConfig` used at voting time.
//!
//! Holds the operator's local configuration plus the latest deny-rule proposals
//! received from committee members over consensus (via
//! `ConsensusTransactionKind::UpdateTransactionDenyConfig`). The effective config is
//! recomputed by [`evaluate_deny_configs`]:
//!
//! - The operator's local `transaction_deny_config` is always applied unconditionally.
//! - Each operator-defined `SharedDenyRuleset` ("pre-listed" ruleset) activates only
//!   when validators holding at least its stake threshold of the *eligible* stake have
//!   each proposed a superset of its rules.
//! - A "default" bucket threshold-gates each individual proposed rule *element*
//!   (deny-list entry or boolean kill switch) that peers have proposed.

use crate::authority::AuthorityState;
use crate::authority::authority_per_epoch_store::AuthorityPerEpochStore;
use crate::authority::authority_store_tables::AuthorityPerpetualTables;
use crate::consensus_adapter::ConsensusAdapter;
use arc_swap::ArcSwap;
use itertools::Itertools;
use parking_lot::Mutex;
use prometheus::{
    IntCounterVec, IntGauge, IntGaugeVec, Registry, register_int_counter_vec_with_registry,
    register_int_gauge_vec_with_registry, register_int_gauge_with_registry,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use sui_config::transaction_deny_config::{
    PeerDenySyncConfig, TransactionDenyConfig, ValidatorEligibility,
};
use sui_types::base_types::AuthorityName;
use sui_types::base_types::ConciseableName;
use sui_types::committee::{Committee, StakeUnit, TOTAL_VOTING_POWER};
use sui_types::error::{SuiError, SuiResult};
use sui_types::messages_consensus::{
    ConsensusTransaction, SharedTransactionDenyConfig, SharedTransactionDenyConfigV1,
    SharedTransactionDenyConfigV2,
};
use sui_types::transaction_deny_rules::{
    DenyElement, DenyElementKind, TransactionDenyRules, TransactionDenyRulesV1,
};
use tracing::{debug, info, warn};
use typed_store::Map;

pub struct TransactionDenyConfigManager {
    self_authority: AuthorityName,
    /// The operator's local configuration at startup. Always applied unconditionally.
    local_config: Arc<TransactionDenyConfig>,
    /// Operator-defined pre-listed rulesets and the "default" bucket settings.
    sync_config: PeerDenySyncConfig,
    /// Latest accepted proposal per committee member. `BTreeMap` for deterministic
    /// iteration order during evaluation.
    peer_configs: Mutex<BTreeMap<AuthorityName, SharedTransactionDenyConfig>>,
    /// Current committee, used for per-validator stake and membership. Replaced on
    /// epoch change via `update_for_committee`.
    committee: ArcSwap<Committee>,
    /// Snapshot of the current effective config used by the voting hot path. Replaced
    /// atomically whenever evaluation produces different rules.
    effective_config: ArcSwap<TransactionDenyConfig>,
    /// Backing store for cross-restart durability of `peer_configs`.
    perpetual: Arc<AuthorityPerpetualTables>,
    /// Serializes the read-modify-write in `allocate_next_broadcast_generation` so
    /// concurrent callers cannot read the same prior generation and hand out duplicates.
    broadcast_generation_lock: Mutex<()>,
    metrics: TransactionDenyConfigMetrics,
}

impl TransactionDenyConfigManager {
    pub fn new(
        self_authority: AuthorityName,
        local_config: TransactionDenyConfig,
        sync_config: PeerDenySyncConfig,
        committee: Arc<Committee>,
        perpetual: Arc<AuthorityPerpetualTables>,
        registry: &Registry,
    ) -> SuiResult<Arc<Self>> {
        sync_config.validate().map_err(SuiError::from)?;
        let local_config = Arc::new(local_config);

        // Seed peer_configs from the perpetual store. Skip our own persisted
        // broadcast: after a restart the operator may have edited the local
        // transaction_deny_config, so a pre-restart self-broadcast could be stale.
        // Startup reconciliation (in sui-node) either re-broadcasts the current local
        // config or withdraws; until that lands we simply don't vote for ourselves
        // rather than vote a possibly-stale snapshot. Entries from validators no longer
        // in the committee are also skipped (and pruned from the DB by the next
        // `update_for_committee`).
        let mut peer_configs = BTreeMap::new();
        for entry in perpetual.shared_transaction_deny_configs.safe_iter() {
            let (authority, msg) = entry.expect("db error reading shared_transaction_deny_configs");
            if authority != self_authority && committee.authority_exists(&authority) {
                peer_configs.insert(authority, msg);
            }
        }

        let metrics = TransactionDenyConfigMetrics::new(registry);
        let evaluation = evaluate(&local_config, &sync_config, &peer_configs, &committee);
        let effective = local_config.with_rules(evaluation.effective_rules.clone());
        metrics.record(
            &local_config,
            active_proposal_count(&peer_configs),
            &evaluation,
        );

        // Named so that an operator can confirm the schemes that took effect: a misspelled
        // config key is ignored without an error.
        let scheme_names = |rules: &TransactionDenyRules| {
            rules
                .denied_signature_schemes
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        info!(
            rulesets = sync_config.rulesets.len(),
            default_buckets = sync_config.default_buckets.len(),
            seeded_proposals = peer_configs.len(),
            local_denied_signature_schemes = %scheme_names(local_config.rules()),
            effective_denied_signature_schemes = %scheme_names(&evaluation.effective_rules),
            "TransactionDenyConfigManager initialized",
        );

        Ok(Arc::new(Self {
            self_authority,
            local_config,
            sync_config,
            peer_configs: Mutex::new(peer_configs),
            committee: ArcSwap::from(committee),
            effective_config: ArcSwap::from_pointee(effective),
            perpetual,
            broadcast_generation_lock: Mutex::new(()),
            metrics,
        }))
    }

    /// Returns the local (operator-configured) deny config. Tests and the admin dump
    /// endpoint use this when they want the unmerged view.
    pub fn local(&self) -> &Arc<TransactionDenyConfig> {
        &self.local_config
    }

    /// Returns the merged effective deny config (local + threshold-gated peer rules).
    pub fn effective_config(&self) -> &ArcSwap<TransactionDenyConfig> {
        &self.effective_config
    }

    /// Snapshot of the currently-cached per-peer proposals.
    pub fn peer_configs_snapshot(&self) -> BTreeMap<AuthorityName, SharedTransactionDenyConfig> {
        self.peer_configs.lock().clone()
    }

    /// Evaluate the current voting state without mutating anything. Used by the admin
    /// dump endpoint for operator visibility.
    pub fn evaluate_status(&self) -> DenyConfigEvaluation {
        let committee = self.committee.load();
        let peer_configs = self.peer_configs.lock();
        evaluate(
            &self.local_config,
            &self.sync_config,
            &peer_configs,
            &committee,
        )
    }

    /// Returns true if this node has ever allocated a broadcast generation — a durable
    /// signal that a pre-restart vote may be outstanding on the network.
    ///
    /// Deliberately not based on our own `shared_transaction_deny_configs` entry: that
    /// entry is written only when the ConsensusHandler processes the commit carrying
    /// our broadcast, which races startup reconciliation — a vote committed but not
    /// yet processed at crash time would be missed. The generation counter is persisted
    /// *before* submission, so it can never miss a broadcast; it can only
    /// over-report (e.g. when the last action was itself a withdrawal), which at
    /// worst costs one redundant withdrawal message.
    pub fn may_have_outstanding_broadcast(&self) -> bool {
        self.perpetual
            .last_broadcast_deny_generation
            .get(&())
            .expect("db error")
            .is_some()
    }

    /// Apply a batch of proposals from a single authenticated sender: `from` must be
    /// the verified origin of `msgs` — the author of the consensus block that carried
    /// them, or this node itself for a just-submitted broadcast.
    pub fn apply_updates(&self, from: AuthorityName, msgs: Vec<SharedTransactionDenyConfig>) {
        if msgs.is_empty() {
            return;
        }
        // Cap on accepted generations: receivers persist the per-authority generation
        // high-water mark until the authority leaves the committee, so accepting a
        // far-future generation (e.g. from a peer's clock excursion) would permanently
        // block that peer's subsequent updates. Ignoring such messages caps the
        // high-water mark at roughly now + drift, making recovery automatic within the
        // same margin. This wall-clock check must live here, on local state only — in
        // the consensus validator it would make block validity nondeterministic across
        // honest validators, and vote-tracker recovery panics if a locally stored block
        // fails re-validation after a backward clock step.
        let max_generation = AuthorityState::unixtime_now_ms()
            .saturating_add(SharedTransactionDenyConfig::MAX_GENERATION_FUTURE_DRIFT_MS);
        let (evaluation, active_proposals) = {
            let mut peer_configs = self.peer_configs.lock();
            // Load the committee inside the critical section so this batch is validated
            // and evaluated against a single committee snapshot — even if
            // `update_for_committee` is concurrently swapping the committee.
            let committee = self.committee.load();
            let mut accepted = false;
            for msg in msgs {
                let authority = msg.authority();
                let generation = msg.generation();
                if authority != from {
                    warn!(
                        authority = %authority.concise(),
                        from = %from.concise(),
                        "Dropping UpdateTransactionDenyConfig: claimed authority does not match sender",
                    );
                    self.metrics
                        .dropped_updates
                        .with_label_values(&["author_mismatch"])
                        .inc();
                    continue;
                }
                if !committee.authority_exists(&authority) {
                    info!(
                        authority = %authority.concise(),
                        "Dropping UpdateTransactionDenyConfig: sender not in committee",
                    );
                    self.metrics
                        .dropped_updates
                        .with_label_values(&["sender_not_in_committee"])
                        .inc();
                    continue;
                }
                if generation > max_generation {
                    warn!(
                        authority = %authority.concise(),
                        generation,
                        "Dropping UpdateTransactionDenyConfig: generation too far in the future",
                    );
                    self.metrics
                        .dropped_updates
                        .with_label_values(&["future_generation"])
                        .inc();
                    continue;
                }
                if let Some(existing) = peer_configs.get(&authority)
                    && existing.generation() >= generation
                {
                    debug!(
                        authority = %authority.concise(),
                        new_generation = generation,
                        existing_generation = existing.generation(),
                        "Dropping UpdateTransactionDenyConfig: stale generation",
                    );
                    self.metrics
                        .dropped_updates
                        .with_label_values(&["stale_generation"])
                        .inc();
                    continue;
                }
                // Persist before swapping in-memory so a crash leaves state consistent.
                self.perpetual
                    .shared_transaction_deny_configs
                    .insert(&authority, &msg)
                    .expect("db error");
                peer_configs.insert(authority, msg);
                accepted = true;
                info!(
                    authority = %authority.concise(),
                    generation,
                    "Accepted UpdateTransactionDenyConfig from committee member",
                );
            }
            if !accepted {
                return;
            }
            (
                evaluate(
                    &self.local_config,
                    &self.sync_config,
                    &peer_configs,
                    &committee,
                ),
                active_proposal_count(&peer_configs),
            )
        };
        self.apply_evaluation(evaluation, active_proposals);
    }

    /// Update the stored committee and prune proposals (in-memory + DB) from any
    /// authority that is no longer a member. Always recomputes the effective config,
    /// since the stake distribution may have shifted even with no departures. Called at
    /// epoch transitions and at startup.
    pub fn update_for_committee(&self, committee: Arc<Committee>) -> SuiResult<()> {
        let (evaluation, active_proposals) = {
            let mut peer_configs = self.peer_configs.lock();
            // Swap the committee inside the critical section so any concurrent
            // `apply_updates` either sees the old committee with the old peer set or
            // the new committee with the pruned peer set — never a mismatched pair.
            self.committee.store(committee.clone());
            let to_remove: Vec<AuthorityName> = peer_configs
                .keys()
                .filter(|name| !committee.authority_exists(name))
                .copied()
                .collect();
            for name in &to_remove {
                self.perpetual
                    .shared_transaction_deny_configs
                    .remove(name)?;
                peer_configs.remove(name);
            }
            if !to_remove.is_empty() {
                info!(
                    pruned = to_remove.len(),
                    "Pruned UpdateTransactionDenyConfig entries for peers no longer in committee",
                );
            }
            (
                evaluate(
                    &self.local_config,
                    &self.sync_config,
                    &peer_configs,
                    &committee,
                ),
                active_proposal_count(&peer_configs),
            )
        };
        self.apply_evaluation(evaluation, active_proposals);
        Ok(())
    }

    /// Allocate the next monotonic generation for an outgoing broadcast. Persists the
    /// returned value before any submission so a crash between allocate-and-send cannot
    /// reuse the generation.
    pub fn allocate_next_broadcast_generation(&self) -> SuiResult<u64> {
        // Hold the lock across the whole read-modify-write: without it, two callers can
        // read the same `last` and each return `last + 1`, colliding on a generation.
        let _guard = self.broadcast_generation_lock.lock();
        let now_ms = AuthorityState::unixtime_now_ms();
        let last = self
            .perpetual
            .last_broadcast_deny_generation
            .get(&())?
            .unwrap_or(0);
        let mut generation = now_ms.max(last.saturating_add(1));
        // A past clock excursion can leave a far-future `last` behind, and peers ignore
        // generations more than MAX_GENERATION_FUTURE_DRIFT_MS ahead of their own
        // clocks (see `apply_updates`) — continuing from it would make every future
        // broadcast a no-op. No correct-clock peer can have accepted a generation past
        // that bound, so restarting from the current clock is safe (at worst briefly
        // stale to peers that accepted a slightly-ahead generation).
        if generation > now_ms + SharedTransactionDenyConfig::MAX_GENERATION_FUTURE_DRIFT_MS {
            warn!(
                last,
                new_generation = now_ms,
                "Persisted broadcast generation is too far in the future; resetting to current time",
            );
            generation = now_ms;
        }
        self.perpetual
            .last_broadcast_deny_generation
            .insert(&(), &generation)?;
        Ok(generation)
    }

    /// Allocate a generation and build the broadcast message.
    fn build_share_message(
        &self,
        rules: Option<TransactionDenyRules>,
        use_v2: bool,
    ) -> SuiResult<SharedTransactionDenyConfig> {
        // Rules that only named signature schemes become a withdrawal when V2 is off.
        let rules = match rules {
            Some(rules) if omits_signature_schemes(&rules, use_v2) => {
                Some(shareable_rules(rules, use_v2)).filter(|rules| !rules.is_empty())
            }
            rules => rules,
        };
        if let Some(rules) = &rules {
            check_share_limits(rules, use_v2).map_err(SuiError::from)?;
        }
        let generation = self.allocate_next_broadcast_generation()?;
        if use_v2 {
            return Ok(SharedTransactionDenyConfig::V2(
                SharedTransactionDenyConfigV2 {
                    authority: self.self_authority,
                    generation,
                    rules,
                },
            ));
        }
        Ok(SharedTransactionDenyConfig::V1(
            SharedTransactionDenyConfigV1 {
                authority: self.self_authority,
                generation,
                rules: rules.map(TransactionDenyRulesV1::from_rules_lossy),
            },
        ))
    }

    /// Publish `Some(rules)` as our proposal (or `None` to withdraw) to the network,
    /// returning the allocated generation.
    pub fn submit_broadcast(
        &self,
        rules: Option<TransactionDenyRules>,
        consensus_adapter: &Arc<ConsensusAdapter>,
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> SuiResult<u64> {
        let use_v2 = epoch_store
            .protocol_config()
            .share_transaction_deny_config_v2();
        let msg = self.build_share_message(rules, use_v2)?;
        let generation = msg.generation();
        let tx = ConsensusTransaction::new_update_transaction_deny_config(msg.clone());
        info!(?tx, "Updating transaction deny config vote");
        consensus_adapter.submit(tx, None, epoch_store, None, None)?;
        // Apply locally right away: validators do not verify their own blocks, so the
        // verification-time path in SuiTxValidator never sees this message, and waiting
        // for the commit handler to apply it would leave our own vote inactive until
        // the message is sequenced.
        self.apply_updates(self.self_authority, vec![msg]);
        Ok(generation)
    }

    /// Republish metrics and atomically swap in the new effective config.
    fn apply_evaluation(&self, evaluation: DenyConfigEvaluation, active_proposals: usize) {
        self.metrics
            .record(&self.local_config, active_proposals, &evaluation);
        let prev = self.effective_config.load();
        if &evaluation.effective_rules != prev.rules() {
            let new_effective = self.local_config.with_rules(evaluation.effective_rules);
            self.effective_config.store(Arc::new(new_effective));
        }
    }
}

/// Whether sharing `rules` under the current protocol version drops their denied
/// signature schemes.
pub fn omits_signature_schemes(rules: &TransactionDenyRules, use_v2: bool) -> bool {
    !use_v2 && !rules.denied_signature_schemes.is_empty()
}

/// Check `rules` against the share limits in the encoding that the current protocol
/// version sends, which is the encoding that receivers check.
pub fn check_share_limits(rules: &TransactionDenyRules, use_v2: bool) -> Result<(), String> {
    if use_v2 {
        rules.check_share_limits()
    } else {
        TransactionDenyRulesV1::from_rules_lossy(shareable_rules(rules.clone(), use_v2))
            .check_share_limits()
    }
}

/// The subset of `rules` that the current protocol version can share.
pub fn shareable_rules(mut rules: TransactionDenyRules, use_v2: bool) -> TransactionDenyRules {
    if omits_signature_schemes(&rules, use_v2) {
        rules.denied_signature_schemes.clear();
    }
    rules
}

/// Evaluate the current voting state from a manager's fields. A free function so `new`
/// (which has no `self` yet) and the instance methods share one wiring.
fn evaluate(
    local_config: &TransactionDenyConfig,
    sync_config: &PeerDenySyncConfig,
    peer_configs: &BTreeMap<AuthorityName, SharedTransactionDenyConfig>,
    committee: &Committee,
) -> DenyConfigEvaluation {
    let rules: BTreeMap<AuthorityName, Cow<'_, TransactionDenyRules>> = peer_configs
        .iter()
        .filter(|(name, _)| committee.authority_exists(name))
        .filter_map(|(name, msg)| msg.rules().map(|rules| (*name, rules)))
        .collect();
    let votes: BTreeMap<AuthorityName, &TransactionDenyRules> = rules
        .iter()
        .map(|(name, rules)| (*name, rules.as_ref()))
        .collect();
    let stakes: BTreeMap<AuthorityName, StakeUnit> = committee
        .members()
        .map(|(name, stake)| (*name, *stake))
        .collect();
    evaluate_deny_configs(local_config.rules(), sync_config, &votes, &stakes)
}

/// Count of committee members with an accepted (`Some`) proposal.
fn active_proposal_count(
    peer_configs: &BTreeMap<AuthorityName, SharedTransactionDenyConfig>,
) -> usize {
    peer_configs.values().filter(|m| !m.is_withdrawal()).count()
}

pub struct PrelistedRulesetStatus {
    pub name: String,
    pub stake_threshold_percent: u16,
    pub eligible_stake: StakeUnit,
    pub voted_stake: StakeUnit,
    pub voters: Vec<AuthorityName>,
    pub active: bool,
}

pub struct DefaultBucketStatus {
    pub name: String,
    pub element_kinds: BTreeSet<DenyElementKind>,
    pub stake_threshold_percent: u16,
    pub eligible_stake: StakeUnit,
    pub applied_elements: Vec<DenyElement>,
}

/// Result of evaluating the deny-config voting state.
pub struct DenyConfigEvaluation {
    /// The merged result — already includes the always-on local rules as its base, so
    /// this is the config to enforce, not a delta.
    pub effective_rules: TransactionDenyRules,
    pub prelisted: Vec<PrelistedRulesetStatus>,
    pub defaults: Vec<DefaultBucketStatus>,
}

/// Returns true if `voted` is at least `percent`% of `eligible` stake.
fn meets_threshold(voted: StakeUnit, eligible: StakeUnit, percent: u16) -> bool {
    if eligible == 0 {
        // Zero eligible stake never meets a threshold.
        return false;
    }
    // `voted / eligible >= percent / 100`, cross-multiplied to stay in integer math.
    // Both sides are bounded by `TOTAL_VOTING_POWER * 100` (1e6), well within `u64`.
    let voted_share = voted * 100;
    let required_share = StakeUnit::from(percent) * eligible;
    voted_share >= required_share
}

/// Total eligible stake under `eligibility`, the denominator for its threshold.
fn eligible_stake(
    eligibility: &ValidatorEligibility,
    stakes: &BTreeMap<AuthorityName, StakeUnit>,
) -> StakeUnit {
    match eligibility {
        ValidatorEligibility::Allowlist(set) => {
            set.iter().filter_map(|name| stakes.get(name)).sum()
        }
        ValidatorEligibility::Denylist(set) => {
            TOTAL_VOTING_POWER
                - set
                    .iter()
                    .filter_map(|name| stakes.get(name))
                    .sum::<StakeUnit>()
        }
    }
}

/// Pure evaluation of the deny-config voting state.
///
/// Each pre-listed ruleset is evaluated independently — a proposal counts as a vote for
/// *every* pre-listed ruleset whose rules it is a superset of (including
/// nested/overlapping rulesets). Each default bucket considers proposed elements
/// whose `DenyElementKind` it claims, threshold-gating them individually. Element kinds
/// not claimed by any bucket cannot be activated through the default path.
pub fn evaluate_deny_configs(
    local_rules: &TransactionDenyRules,
    sync_config: &PeerDenySyncConfig,
    votes: &BTreeMap<AuthorityName, &TransactionDenyRules>,
    stakes: &BTreeMap<AuthorityName, StakeUnit>,
) -> DenyConfigEvaluation {
    let prelisted: Vec<PrelistedRulesetStatus> = sync_config
        .rulesets
        .iter()
        .map(|ruleset| {
            let eligible_stake = eligible_stake(&ruleset.threshold.eligibility, stakes);
            // Collect the voter names and sum their stake in a single pass.
            let (voters, voted_stake): (Vec<AuthorityName>, StakeUnit) = votes
                .iter()
                .filter_map(|(name, rules)| {
                    let stake = stakes.get(name)?;
                    (ruleset.threshold.eligibility.is_eligible(name)
                        && rules.is_superset_of(&ruleset.rules))
                    .then_some((*name, *stake))
                })
                .fold((Vec::new(), 0), |(mut voters, total), (name, stake)| {
                    voters.push(name);
                    (voters, total + stake)
                });
            PrelistedRulesetStatus {
                name: ruleset.name.clone(),
                stake_threshold_percent: ruleset.threshold.stake_threshold_percent,
                eligible_stake,
                voted_stake,
                active: meets_threshold(
                    voted_stake,
                    eligible_stake,
                    ruleset.threshold.stake_threshold_percent,
                ),
                voters,
            }
        })
        .collect();

    // Build a kind → bucket-index lookup once. `validate()` guarantees each kind
    // appears in at most one bucket.
    let kind_to_bucket: BTreeMap<DenyElementKind, usize> = sync_config
        .default_buckets
        .iter()
        .enumerate()
        .flat_map(|(idx, bucket)| bucket.element_kinds.iter().map(move |k| (*k, idx)))
        .collect();

    // For each bucket, accumulate per-element stake from voters eligible for that
    // bucket. Initialize one entry per bucket so the parallel index lookup is safe.
    let mut per_bucket_element_stake: Vec<BTreeMap<DenyElement, StakeUnit>> =
        vec![BTreeMap::new(); sync_config.default_buckets.len()];
    for (name, rules) in votes {
        let Some(stake) = stakes.get(name) else {
            continue;
        };
        for element in rules.elements() {
            let Some(&bucket_idx) = kind_to_bucket.get(&element.kind()) else {
                continue;
            };
            let bucket = &sync_config.default_buckets[bucket_idx];
            if !bucket.threshold.eligibility.is_eligible(name) {
                continue;
            }
            *per_bucket_element_stake[bucket_idx]
                .entry(element)
                .or_default() += *stake;
        }
    }

    let defaults: Vec<DefaultBucketStatus> = sync_config
        .default_buckets
        .iter()
        .zip_eq(per_bucket_element_stake)
        .map(|(bucket, element_stake)| {
            let eligible_stake = eligible_stake(&bucket.threshold.eligibility, stakes);
            let applied_elements: Vec<DenyElement> = element_stake
                .into_iter()
                .filter(|(_, stake)| {
                    meets_threshold(
                        *stake,
                        eligible_stake,
                        bucket.threshold.stake_threshold_percent,
                    )
                })
                .map(|(element, _)| element)
                .collect();
            DefaultBucketStatus {
                name: bucket.name.clone(),
                element_kinds: bucket.element_kinds.clone(),
                stake_threshold_percent: bucket.threshold.stake_threshold_percent,
                eligible_stake,
                applied_elements,
            }
        })
        .collect();

    let mut effective_rules = local_rules.clone();
    for (ruleset, status) in sync_config.rulesets.iter().zip_eq(&prelisted) {
        if status.active {
            effective_rules.merge(&ruleset.rules);
        }
    }
    for default in &defaults {
        for element in &default.applied_elements {
            effective_rules.apply_element(element);
        }
    }

    DenyConfigEvaluation {
        effective_rules,
        prelisted,
        defaults,
    }
}

/// Gauges describing one view of a `TransactionDenyRules` — either the operator's local
/// rules or the post-merge effective rules. Both views publish the same metric shape.
struct DenyRulesGauges {
    user_transaction_disabled: IntGauge,
    shared_object_disabled: IntGauge,
    package_publish_disabled: IntGauge,
    package_upgrade_disabled: IntGauge,
    num_denied_objects: IntGauge,
    num_denied_packages: IntGauge,
    num_denied_addresses: IntGauge,
    num_denied_signature_schemes: IntGauge,
}

impl DenyRulesGauges {
    fn new(registry: &Registry, prefix: &str, layer_help: &str) -> Self {
        let gauge = |name: &str, help: String| {
            let g = IntGauge::new(format!("{prefix}_{name}"), help).unwrap();
            registry.register(Box::new(g.clone())).unwrap();
            g
        };
        Self {
            user_transaction_disabled: gauge(
                "user_transaction_disabled",
                format!("1 if user_transaction_disabled is set in the {layer_help}"),
            ),
            shared_object_disabled: gauge(
                "shared_object_disabled",
                format!("1 if shared_object_disabled is set in the {layer_help}"),
            ),
            package_publish_disabled: gauge(
                "package_publish_disabled",
                format!("1 if package_publish_disabled is set in the {layer_help}"),
            ),
            package_upgrade_disabled: gauge(
                "package_upgrade_disabled",
                format!("1 if package_upgrade_disabled is set in the {layer_help}"),
            ),
            num_denied_objects: gauge(
                "num_denied_objects",
                format!("Number of objects in the {layer_help} object_deny_list"),
            ),
            num_denied_packages: gauge(
                "num_denied_packages",
                format!("Number of packages in the {layer_help} package_deny_list"),
            ),
            num_denied_addresses: gauge(
                "num_denied_addresses",
                format!("Number of addresses in the {layer_help} address_deny_list"),
            ),
            num_denied_signature_schemes: gauge(
                "num_denied_signature_schemes",
                format!("Number of signature schemes denied in the {layer_help}"),
            ),
        }
    }

    fn set_from(&self, rules: &TransactionDenyRules) {
        self.user_transaction_disabled
            .set(rules.user_transaction_disabled as i64);
        self.shared_object_disabled
            .set(rules.shared_object_disabled as i64);
        self.package_publish_disabled
            .set(rules.package_publish_disabled as i64);
        self.package_upgrade_disabled
            .set(rules.package_upgrade_disabled as i64);
        self.num_denied_objects
            .set(rules.object_deny_list.len() as i64);
        self.num_denied_packages
            .set(rules.package_deny_list.len() as i64);
        self.num_denied_addresses
            .set(rules.address_deny_list.len() as i64);
        self.num_denied_signature_schemes
            .set(rules.denied_signature_schemes.len() as i64);
    }
}

/// Prometheus metrics for the deny config manager. Distinguishes the operator's local
/// rules from the post-merge effective rules, and exposes per-pre-listed-config voting
/// status so dashboards can see "config X is one validator away from activating."
pub struct TransactionDenyConfigMetrics {
    local: DenyRulesGauges,
    effective: DenyRulesGauges,
    active_proposals: IntGauge,
    dropped_updates: IntCounterVec,
    default_bucket_applied_elements: IntGaugeVec,
    default_bucket_eligible_stake: IntGaugeVec,
    shared_config_active: IntGaugeVec,
    shared_config_voted_bps: IntGaugeVec,
    shared_config_eligible_stake: IntGaugeVec,
}

impl TransactionDenyConfigMetrics {
    pub fn new(registry: &Registry) -> Self {
        Self {
            // The `tx_deny_config_*` prefix matches the legacy gauges that lived in
            // `sui_config::node_config_metrics`, so existing dashboards keep working.
            local: DenyRulesGauges::new(registry, "tx_deny_config", "local config"),
            effective: DenyRulesGauges::new(
                registry,
                "tx_deny_effective",
                "effective config (local + threshold-gated peer rules)",
            ),
            active_proposals: register_int_gauge_with_registry!(
                "tx_deny_active_proposals",
                "Number of committee members with an accepted (Some) deny-rule proposal",
                registry,
            )
            .unwrap(),
            dropped_updates: register_int_counter_vec_with_registry!(
                "tx_deny_dropped_updates",
                "Number of UpdateTransactionDenyConfig messages dropped without effect, by reason",
                &["reason"],
                registry,
            )
            .unwrap(),
            default_bucket_applied_elements: register_int_gauge_vec_with_registry!(
                "tx_deny_default_bucket_applied_elements",
                "Number of rule elements activated via this default bucket",
                &["bucket"],
                registry,
            )
            .unwrap(),
            default_bucket_eligible_stake: register_int_gauge_vec_with_registry!(
                "tx_deny_default_bucket_eligible_stake",
                "Total eligible voting stake (denominator) for this default bucket",
                &["bucket"],
                registry,
            )
            .unwrap(),
            shared_config_active: register_int_gauge_vec_with_registry!(
                "tx_deny_ruleset_active",
                "1 if this pre-listed ruleset currently meets its stake threshold",
                &["ruleset"],
                registry,
            )
            .unwrap(),
            shared_config_voted_bps: register_int_gauge_vec_with_registry!(
                "tx_deny_ruleset_voted_bps",
                "Voted stake as basis points of eligible stake for this pre-listed ruleset",
                &["ruleset"],
                registry,
            )
            .unwrap(),
            shared_config_eligible_stake: register_int_gauge_vec_with_registry!(
                "tx_deny_ruleset_eligible_stake",
                "Total eligible voting stake for this pre-listed ruleset",
                &["ruleset"],
                registry,
            )
            .unwrap(),
        }
    }

    pub fn record(
        &self,
        local: &TransactionDenyConfig,
        active_proposals: usize,
        evaluation: &DenyConfigEvaluation,
    ) {
        self.local.set_from(local.rules());
        self.effective.set_from(&evaluation.effective_rules);
        self.active_proposals.set(active_proposals as i64);

        for status in &evaluation.prelisted {
            let labels = &[status.name.as_str()];
            self.shared_config_active
                .with_label_values(labels)
                .set(status.active as i64);
            self.shared_config_voted_bps
                .with_label_values(labels)
                .set(stake_bps(status.voted_stake, status.eligible_stake));
            self.shared_config_eligible_stake
                .with_label_values(labels)
                .set(status.eligible_stake as i64);
        }

        for default in &evaluation.defaults {
            let labels = &[default.name.as_str()];
            self.default_bucket_applied_elements
                .with_label_values(labels)
                .set(default.applied_elements.len() as i64);
            self.default_bucket_eligible_stake
                .with_label_values(labels)
                .set(default.eligible_stake as i64);
        }
    }
}

fn stake_bps(voted: StakeUnit, eligible: StakeUnit) -> i64 {
    if eligible == 0 {
        0
    } else {
        ((voted as u128 * 10_000) / eligible as u128) as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastcrypto::traits::VerifyingKey;
    use sui_config::transaction_deny_config::{
        DefaultDenyBucket, SharedDenyRuleThreshold, SharedDenyRuleset,
        TransactionDenyConfigBuilder, ValidatorEligibility,
    };
    use sui_types::base_types::{ObjectID, dbg_addr};
    use sui_types::crypto::SignatureScheme;

    fn fake_name(byte: u8) -> AuthorityName {
        AuthorityName::new([byte; sui_types::crypto::AuthorityPublicKey::LENGTH])
    }

    /// A `TransactionDenyRules` denying the objects identified by `bytes` — the common
    /// proposal/ruleset fixture across these tests.
    fn rules_with_objects(bytes: &[u8]) -> TransactionDenyRules {
        TransactionDenyRules {
            object_deny_list: bytes
                .iter()
                .map(|b| ObjectID::from_single_byte(*b))
                .collect(),
            ..Default::default()
        }
    }

    fn prelisted(
        name: &str,
        rules: TransactionDenyRules,
        eligibility: ValidatorEligibility,
        threshold: u16,
    ) -> SharedDenyRuleset {
        SharedDenyRuleset {
            name: name.to_string(),
            rules,
            threshold: SharedDenyRuleThreshold {
                eligibility,
                stake_threshold_percent: threshold,
            },
        }
    }

    fn default_bucket(
        name: &str,
        kinds: &[DenyElementKind],
        eligibility: ValidatorEligibility,
        threshold: u16,
    ) -> DefaultDenyBucket {
        DefaultDenyBucket {
            name: name.to_string(),
            element_kinds: kinds.iter().copied().collect(),
            threshold: SharedDenyRuleThreshold {
                eligibility,
                stake_threshold_percent: threshold,
            },
        }
    }

    // ===== Pure-evaluator tests (synthetic names + stakes, no committee) =====

    fn equal_stakes(names: &[AuthorityName]) -> BTreeMap<AuthorityName, StakeUnit> {
        names.iter().map(|n| (*n, 2500)).collect()
    }

    fn vote_refs(
        owned: &BTreeMap<AuthorityName, TransactionDenyRules>,
    ) -> BTreeMap<AuthorityName, &TransactionDenyRules> {
        owned.iter().map(|(name, rules)| (*name, rules)).collect()
    }

    #[test]
    fn meets_threshold_is_inclusive_and_handles_zero_eligible() {
        // Inclusive: exactly at the threshold counts.
        assert!(meets_threshold(5000, 10000, 50));
        assert!(!meets_threshold(4999, 10000, 50));
        // Zero eligible stake never meets a threshold.
        assert!(!meets_threshold(0, 0, 0));
    }

    #[test]
    fn evaluate_prelisted_threshold() {
        let names: Vec<_> = (1..=4).map(fake_name).collect();
        let stakes = equal_stakes(&names);
        let local = TransactionDenyConfigBuilder::new().build();
        let sync = PeerDenySyncConfig {
            rulesets: vec![prelisted(
                "c",
                rules_with_objects(&[1]),
                ValidatorEligibility::Allowlist(names.iter().copied().collect()),
                60,
            )],
            ..Default::default()
        };

        // 2/4 voters = 5000 stake = 50%, below the 60% threshold -> inactive.
        let votes: BTreeMap<_, _> = names[..2]
            .iter()
            .map(|n| (*n, rules_with_objects(&[1])))
            .collect();
        let eval = evaluate_deny_configs(local.rules(), &sync, &vote_refs(&votes), &stakes);
        assert!(!eval.prelisted[0].active);
        assert!(
            !eval
                .effective_rules
                .object_deny_list
                .contains(&ObjectID::from_single_byte(1))
        );

        // 3/4 voters = 7500 stake = 75% >= 60% -> active.
        let votes: BTreeMap<_, _> = names[..3]
            .iter()
            .map(|n| (*n, rules_with_objects(&[1])))
            .collect();
        let eval = evaluate_deny_configs(local.rules(), &sync, &vote_refs(&votes), &stakes);
        assert!(eval.prelisted[0].active);
        assert!(
            eval.effective_rules
                .object_deny_list
                .contains(&ObjectID::from_single_byte(1))
        );
    }

    #[test]
    fn evaluate_superset_votes_for_overlapping_and_nested_configs() {
        let names: Vec<_> = (1..=4).map(fake_name).collect();
        let stakes = equal_stakes(&names);
        let local = TransactionDenyConfigBuilder::new().build();
        let all = ValidatorEligibility::Allowlist(names.iter().copied().collect());
        let sync = PeerDenySyncConfig {
            rulesets: vec![
                // Partial overlap with `y`, and a subset of `z`.
                prelisted("x", rules_with_objects(&[1, 2]), all.clone(), 50),
                prelisted("y", rules_with_objects(&[2, 3]), all.clone(), 50),
                // Nesting: superset of `x`.
                prelisted("z", rules_with_objects(&[1, 2, 3]), all, 50),
            ],
            ..Default::default()
        };

        // 3/4 validators each propose {1,2,3} — a superset of all three configs.
        let votes: BTreeMap<_, _> = names[..3]
            .iter()
            .map(|n| (*n, rules_with_objects(&[1, 2, 3])))
            .collect();
        let eval = evaluate_deny_configs(local.rules(), &sync, &vote_refs(&votes), &stakes);
        assert!(eval.prelisted.iter().all(|p| p.active));

        // A proposal of just {1,2} votes for `x` only (superset of x, not y or z).
        let votes: BTreeMap<_, _> = names[..3]
            .iter()
            .map(|n| (*n, rules_with_objects(&[1, 2])))
            .collect();
        let eval = evaluate_deny_configs(local.rules(), &sync, &vote_refs(&votes), &stakes);
        assert!(eval.prelisted[0].active); // x
        assert!(!eval.prelisted[1].active); // y
        assert!(!eval.prelisted[2].active); // z
    }

    #[test]
    fn evaluate_allowlist_vs_denylist_eligibility() {
        let names: Vec<_> = (1..=4).map(fake_name).collect();
        let stakes = equal_stakes(&names);
        let local = TransactionDenyConfigBuilder::new().build();

        // Allowlist of only names[0..2]: eligible stake is 5000. Only names[1] votes
        // among the eligible (2500 = 50%), which is below the 60% threshold.
        let allow = PeerDenySyncConfig {
            rulesets: vec![prelisted(
                "c",
                rules_with_objects(&[1]),
                ValidatorEligibility::Allowlist(names[..2].iter().copied().collect()),
                60,
            )],
            ..Default::default()
        };
        // names[2] and names[3] vote but are not eligible -> no effect.
        let votes: BTreeMap<_, _> = names[1..]
            .iter()
            .map(|n| (*n, rules_with_objects(&[1])))
            .collect();
        let eval = evaluate_deny_configs(local.rules(), &allow, &vote_refs(&votes), &stakes);
        assert_eq!(eval.prelisted[0].eligible_stake, 5000);
        assert_eq!(eval.prelisted[0].voted_stake, 2500); // only names[1] is eligible
        assert!(!eval.prelisted[0].active);

        // Denylist of names[0]: eligible stake is 7500 (names[1..4]).
        let deny = PeerDenySyncConfig {
            rulesets: vec![prelisted(
                "c",
                rules_with_objects(&[1]),
                ValidatorEligibility::Denylist([names[0]].into_iter().collect()),
                50,
            )],
            ..Default::default()
        };
        let eval = evaluate_deny_configs(local.rules(), &deny, &vote_refs(&votes), &stakes);
        assert_eq!(eval.prelisted[0].eligible_stake, 7500);
        assert_eq!(eval.prelisted[0].voted_stake, 7500);
        assert!(eval.prelisted[0].active);
    }

    #[test]
    fn evaluate_default_per_element() {
        let names: Vec<_> = (1..=4).map(fake_name).collect();
        let stakes = equal_stakes(&names);
        let local = TransactionDenyConfigBuilder::new().build();
        let sync = PeerDenySyncConfig {
            default_buckets: vec![default_bucket(
                "objs",
                &[DenyElementKind::Object],
                ValidatorEligibility::default(),
                50,
            )],
            ..Default::default()
        };

        // Object 1 proposed by 3 validators (active); object 2 by only 1 (inactive).
        let mut votes = BTreeMap::new();
        votes.insert(names[0], rules_with_objects(&[1, 2]));
        votes.insert(names[1], rules_with_objects(&[1]));
        votes.insert(names[2], rules_with_objects(&[1]));
        let eval = evaluate_deny_configs(local.rules(), &sync, &vote_refs(&votes), &stakes);
        assert!(
            eval.effective_rules
                .object_deny_list
                .contains(&ObjectID::from_single_byte(1))
        );
        assert!(
            !eval
                .effective_rules
                .object_deny_list
                .contains(&ObjectID::from_single_byte(2))
        );
        assert_eq!(eval.defaults.len(), 1);
        assert_eq!(
            eval.defaults[0].applied_elements,
            vec![DenyElement::Object(ObjectID::from_single_byte(1))]
        );
    }

    #[test]
    fn evaluate_element_counts_for_both_prelisted_and_default() {
        let names: Vec<_> = (1..=4).map(fake_name).collect();
        let stakes = equal_stakes(&names);
        let local = TransactionDenyConfigBuilder::new().build();
        let all = ValidatorEligibility::Allowlist(names.iter().copied().collect());
        // Pre-listed ruleset `c` requires 90% (unreachable here); default requires 50%.
        let sync = PeerDenySyncConfig {
            rulesets: vec![prelisted("c", rules_with_objects(&[1]), all, 90)],
            default_buckets: vec![default_bucket(
                "objs",
                &[DenyElementKind::Object],
                ValidatorEligibility::default(),
                50,
            )],
            ..Default::default()
        };
        // 3/4 propose object 1: pre-listed ruleset `c` stays inactive (below 90%),
        // but the default bucket still applies it, counting it there independently.
        let votes: BTreeMap<_, _> = names[..3]
            .iter()
            .map(|n| (*n, rules_with_objects(&[1])))
            .collect();
        let eval = evaluate_deny_configs(local.rules(), &sync, &vote_refs(&votes), &stakes);
        assert!(!eval.prelisted[0].active);
        assert!(
            eval.effective_rules
                .object_deny_list
                .contains(&ObjectID::from_single_byte(1))
        );
    }

    #[test]
    fn evaluate_default_buckets_segregate_by_kind() {
        // Two buckets with different thresholds. All four validators vote both an
        // object and `UserTransactionDisabled`. The object kind is in bucket A at
        // 50% (≤ 75% achieved, activates); the kill-switch kind is in bucket B at
        // 90% (> 75% achieved, does not activate).
        let names: Vec<_> = (1..=4).map(fake_name).collect();
        let stakes = equal_stakes(&names);
        let local = TransactionDenyConfigBuilder::new().build();
        let sync = PeerDenySyncConfig {
            default_buckets: vec![
                default_bucket(
                    "objs",
                    &[DenyElementKind::Object],
                    ValidatorEligibility::default(),
                    50,
                ),
                default_bucket(
                    "kill-switches",
                    &[DenyElementKind::UserTransactionDisabled],
                    ValidatorEligibility::default(),
                    90,
                ),
            ],
            ..Default::default()
        };

        let proposal = TransactionDenyRules {
            object_deny_list: [ObjectID::from_single_byte(1)].into_iter().collect(),
            user_transaction_disabled: true,
            ..Default::default()
        };
        let votes: BTreeMap<_, _> = names[..3].iter().map(|n| (*n, proposal.clone())).collect();
        let eval = evaluate_deny_configs(local.rules(), &sync, &vote_refs(&votes), &stakes);

        assert!(
            eval.effective_rules
                .object_deny_list
                .contains(&ObjectID::from_single_byte(1))
        );
        assert!(!eval.effective_rules.user_transaction_disabled);
        assert_eq!(eval.defaults.len(), 2);
        assert_eq!(
            eval.defaults[0].applied_elements,
            vec![DenyElement::Object(ObjectID::from_single_byte(1))],
        );
        assert!(eval.defaults[1].applied_elements.is_empty());
    }

    #[test]
    fn evaluate_default_unconfigured_kind_never_applies() {
        // The lone default bucket covers `Object` only. `UserTransactionDisabled` is
        // claimed by no bucket, so even unanimous votes leave it inactive.
        let names: Vec<_> = (1..=4).map(fake_name).collect();
        let stakes = equal_stakes(&names);
        let local = TransactionDenyConfigBuilder::new().build();
        let sync = PeerDenySyncConfig {
            default_buckets: vec![default_bucket(
                "objs",
                &[DenyElementKind::Object],
                ValidatorEligibility::default(),
                50,
            )],
            ..Default::default()
        };

        let proposal = TransactionDenyRules {
            user_transaction_disabled: true,
            ..Default::default()
        };
        let votes: BTreeMap<_, _> = names.iter().map(|n| (*n, proposal.clone())).collect();
        let eval = evaluate_deny_configs(local.rules(), &sync, &vote_refs(&votes), &stakes);

        assert!(!eval.effective_rules.user_transaction_disabled);
        assert!(eval.defaults[0].applied_elements.is_empty());
    }

    #[test]
    fn evaluate_default_bucket_eligibility_is_per_bucket() {
        // Two buckets covering disjoint kinds with disjoint eligibility sets.
        // names[0..2] are eligible for `objs`; names[2..4] for `kill-switches`.
        // A voter eligible for one bucket but not the other contributes only to the
        // bucket that lists them.
        let names: Vec<_> = (1..=4).map(fake_name).collect();
        let stakes = equal_stakes(&names);
        let local = TransactionDenyConfigBuilder::new().build();
        let objs_allowlist = ValidatorEligibility::Allowlist(names[..2].iter().copied().collect());
        let kill_allowlist = ValidatorEligibility::Allowlist(names[2..].iter().copied().collect());
        let sync = PeerDenySyncConfig {
            default_buckets: vec![
                default_bucket("objs", &[DenyElementKind::Object], objs_allowlist, 50),
                default_bucket(
                    "kill-switches",
                    &[DenyElementKind::UserTransactionDisabled],
                    kill_allowlist,
                    50,
                ),
            ],
            ..Default::default()
        };

        // Every validator proposes both an object and `UserTransactionDisabled`.
        let proposal = TransactionDenyRules {
            object_deny_list: [ObjectID::from_single_byte(1)].into_iter().collect(),
            user_transaction_disabled: true,
            ..Default::default()
        };
        let votes: BTreeMap<_, _> = names.iter().map(|n| (*n, proposal.clone())).collect();
        let eval = evaluate_deny_configs(local.rules(), &sync, &vote_refs(&votes), &stakes);

        // Bucket A: only names[0..2] (5000 stake = 100% of eligible) vote for the
        // object — activates.
        assert_eq!(eval.defaults[0].eligible_stake, 5000);
        assert_eq!(
            eval.defaults[0].applied_elements,
            vec![DenyElement::Object(ObjectID::from_single_byte(1))],
        );
        // Bucket B: only names[2..4] (5000 stake = 100% of eligible) vote for the
        // kill switch — activates.
        assert_eq!(eval.defaults[1].eligible_stake, 5000);
        assert_eq!(
            eval.defaults[1].applied_elements,
            vec![DenyElement::UserTransactionDisabled],
        );
        assert!(
            eval.effective_rules
                .object_deny_list
                .contains(&ObjectID::from_single_byte(1))
        );
        assert!(eval.effective_rules.user_transaction_disabled);
    }

    #[test]
    fn evaluate_local_rules_always_applied() {
        let names: Vec<_> = (1..=4).map(fake_name).collect();
        let stakes = equal_stakes(&names);
        let local = TransactionDenyConfigBuilder::new()
            .add_denied_address(dbg_addr(9))
            .build();
        let sync = PeerDenySyncConfig::default();
        let eval = evaluate_deny_configs(local.rules(), &sync, &BTreeMap::new(), &stakes);
        assert!(
            eval.effective_rules
                .address_deny_list
                .contains(&dbg_addr(9))
        );
    }

    // ===== Manager tests (real committee so authority names are valid) =====

    fn test_committee(size: usize) -> (Arc<Committee>, Vec<AuthorityName>) {
        let (committee, _kps) =
            Committee::new_simple_test_committee_with_normalized_voting_power(vec![1; size]);
        let names: Vec<AuthorityName> = committee.names().copied().collect();
        (Arc::new(committee), names)
    }

    fn open_perpetual() -> (tempfile::TempDir, Arc<AuthorityPerpetualTables>) {
        let dir = tempfile::tempdir().unwrap();
        let perpetual = Arc::new(AuthorityPerpetualTables::open(dir.path(), None, None));
        (dir, perpetual)
    }

    fn manager_with(
        self_authority: AuthorityName,
        local: TransactionDenyConfig,
        sync_config: PeerDenySyncConfig,
        committee: Arc<Committee>,
    ) -> (Arc<TransactionDenyConfigManager>, tempfile::TempDir) {
        let (dir, perpetual) = open_perpetual();
        let registry = Registry::new();
        let manager = TransactionDenyConfigManager::new(
            self_authority,
            local,
            sync_config,
            committee,
            perpetual,
            &registry,
        )
        .unwrap();
        (manager, dir)
    }

    fn make_msg(
        authority: AuthorityName,
        generation: u64,
        rules: Option<TransactionDenyRules>,
    ) -> SharedTransactionDenyConfig {
        SharedTransactionDenyConfig::V2(SharedTransactionDenyConfigV2 {
            authority,
            generation,
            rules,
        })
    }

    /// A pre-listed ruleset eligible for the whole committee at a 50% threshold.
    fn sync_with_prelisted(committee: &Committee) -> PeerDenySyncConfig {
        PeerDenySyncConfig {
            rulesets: vec![prelisted(
                "c",
                rules_with_objects(&[1]),
                ValidatorEligibility::Allowlist(committee.names().copied().collect()),
                50,
            )],
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn apply_updates_rejects_non_committee_sender() {
        let (committee, names) = test_committee(4);
        let local = TransactionDenyConfigBuilder::new().build();
        let (manager, _dir) =
            manager_with(names[0], local, sync_with_prelisted(&committee), committee);

        let outsider = fake_name(200);
        manager.apply_updates(
            outsider,
            vec![make_msg(outsider, 1, Some(rules_with_objects(&[1])))],
        );
        assert!(manager.peer_configs_snapshot().is_empty());
    }

    /// A message claiming an authority other than the authenticated sender is dropped,
    /// even when both are committee members.
    #[tokio::test(flavor = "multi_thread")]
    async fn apply_updates_drops_author_mismatch() {
        let (committee, names) = test_committee(4);
        let local = TransactionDenyConfigBuilder::new().build();
        let (manager, _dir) =
            manager_with(names[0], local, sync_with_prelisted(&committee), committee);

        manager.apply_updates(
            names[2],
            vec![make_msg(names[1], 1, Some(rules_with_objects(&[1])))],
        );
        assert!(manager.peer_configs_snapshot().is_empty());
    }

    /// A self-originated message (as applied by `submit_broadcast`) is accepted like
    /// any peer's — it is not dropped as a self-loopback.
    #[tokio::test(flavor = "multi_thread")]
    async fn apply_updates_accepts_self_broadcast() {
        let (committee, names) = test_committee(4);
        let local = TransactionDenyConfigBuilder::new().build();
        let (manager, _dir) =
            manager_with(names[0], local, sync_with_prelisted(&committee), committee);

        manager.apply_updates(
            names[0],
            vec![make_msg(names[0], 1, Some(rules_with_objects(&[1])))],
        );
        let snapshot = manager.peer_configs_snapshot();
        assert!(
            snapshot.contains_key(&names[0]),
            "self-broadcast should be accepted into peer_configs",
        );
        // It also counts as a vote: self is one voter for ruleset `c`.
        let status = manager.evaluate_status();
        assert_eq!(status.prelisted[0].voters, vec![names[0]]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn apply_updates_ignores_stale_generations() {
        let (committee, names) = test_committee(4);
        let local = TransactionDenyConfigBuilder::new().build();
        let (manager, _dir) =
            manager_with(names[0], local, sync_with_prelisted(&committee), committee);

        manager.apply_updates(
            names[1],
            vec![make_msg(names[1], 100, Some(rules_with_objects(&[1])))],
        );
        // Older generation must be dropped even though it carries different rules.
        manager.apply_updates(
            names[1],
            vec![make_msg(names[1], 50, Some(rules_with_objects(&[2])))],
        );
        let snapshot = manager.peer_configs_snapshot();
        assert_eq!(snapshot.get(&names[1]).unwrap().generation(), 100);
    }

    /// A far-future generation must be ignored entirely — in particular it must not
    /// advance the persisted high-water mark, or it would permanently block the
    /// sender's subsequent (sane) updates.
    #[tokio::test(flavor = "multi_thread")]
    async fn apply_updates_ignores_far_future_generations() {
        let (committee, names) = test_committee(4);
        let local = TransactionDenyConfigBuilder::new().build();
        let (manager, _dir) =
            manager_with(names[0], local, sync_with_prelisted(&committee), committee);

        let now_ms = AuthorityState::unixtime_now_ms();
        let far_future =
            now_ms + SharedTransactionDenyConfig::MAX_GENERATION_FUTURE_DRIFT_MS + 600_000;
        manager.apply_updates(
            names[1],
            vec![make_msg(
                names[1],
                far_future,
                Some(rules_with_objects(&[1])),
            )],
        );
        assert!(manager.peer_configs_snapshot().is_empty());

        // A sane generation from the same sender still lands afterwards.
        manager.apply_updates(
            names[1],
            vec![make_msg(names[1], now_ms, Some(rules_with_objects(&[2])))],
        );
        assert_eq!(
            manager
                .peer_configs_snapshot()
                .get(&names[1])
                .unwrap()
                .generation(),
            now_ms
        );
    }

    /// On construction the manager seeds `peer_configs` from the perpetual store,
    /// keeping committee peers but skipping (a) its own persisted broadcast — which a
    /// since-edited local config could have made stale — and (b) authorities no longer
    /// in the committee.
    #[tokio::test(flavor = "multi_thread")]
    async fn new_seeds_committee_peers_only() {
        let (committee, names) = test_committee(4);
        let (dir, perpetual) = open_perpetual();
        // Self, a committee peer, and an outsider all have a persisted broadcast.
        for authority in [names[0], names[1], fake_name(200)] {
            perpetual
                .shared_transaction_deny_configs
                .insert(
                    &authority,
                    &make_msg(authority, 5, Some(rules_with_objects(&[1]))),
                )
                .unwrap();
        }

        let registry = Registry::new();
        let manager = TransactionDenyConfigManager::new(
            names[0],
            TransactionDenyConfigBuilder::new().build(),
            sync_with_prelisted(&committee),
            committee,
            perpetual,
            &registry,
        )
        .unwrap();

        let snapshot = manager.peer_configs_snapshot();
        assert!(
            snapshot.contains_key(&names[1]),
            "committee peer should be seeded",
        );
        assert!(
            !snapshot.contains_key(&names[0]),
            "own persisted broadcast must not be seeded",
        );
        assert!(
            !snapshot.contains_key(&fake_name(200)),
            "non-committee authority must not be seeded",
        );
        drop(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_for_committee_prunes_departed_peer() {
        let (committee, names) = test_committee(4);
        let local = TransactionDenyConfigBuilder::new().build();
        let (manager, _dir) = manager_with(
            names[0],
            local,
            sync_with_prelisted(&committee),
            committee.clone(),
        );

        manager.apply_updates(
            names[1],
            vec![make_msg(names[1], 1, Some(rules_with_objects(&[1])))],
        );
        assert!(manager.peer_configs_snapshot().contains_key(&names[1]));

        // New committee drops names[1]; the manager prunes its cached entry.
        let remaining: BTreeMap<AuthorityName, StakeUnit> = committee
            .members()
            .filter(|&&(name, _)| name != names[1])
            .map(|(name, _)| (*name, 1))
            .collect();
        let new_committee = Arc::new(Committee::new_for_testing_with_normalized_voting_power(
            committee.epoch(),
            remaining,
        ));
        manager.update_for_committee(new_committee).unwrap();
        assert!(!manager.peer_configs_snapshot().contains_key(&names[1]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn withdrawal_clears_contribution_but_keeps_row() {
        let (committee, names) = test_committee(4);
        let local = TransactionDenyConfigBuilder::new().build();
        let sync = PeerDenySyncConfig {
            default_buckets: vec![default_bucket(
                "objs",
                &[DenyElementKind::Object],
                ValidatorEligibility::default(),
                10,
            )],
            ..Default::default()
        };
        let (manager, _dir) = manager_with(names[0], local, sync, committee);

        manager.apply_updates(
            names[1],
            vec![make_msg(names[1], 10, Some(rules_with_objects(&[1])))],
        );
        assert!(
            manager
                .effective_config()
                .load()
                .get_object_deny_set()
                .contains(&ObjectID::from_single_byte(1))
        );

        manager.apply_updates(names[1], vec![make_msg(names[1], 11, None)]);
        assert!(
            manager
                .effective_config()
                .load()
                .get_object_deny_set()
                .is_empty()
        );
        // Row kept (rules=None) so a delayed older `Some` can't resurrect it.
        let snapshot = manager.peer_configs_snapshot();
        let entry = snapshot.get(&names[1]).unwrap();
        assert_eq!(entry.generation(), 11);
        assert!(entry.rules().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn allocate_next_broadcast_generation_is_monotonic() {
        let (committee, names) = test_committee(4);
        let local = TransactionDenyConfigBuilder::new().build();
        let (manager, _dir) =
            manager_with(names[0], local, PeerDenySyncConfig::default(), committee);

        let g1 = manager.allocate_next_broadcast_generation().unwrap();
        let g2 = manager.allocate_next_broadcast_generation().unwrap();
        let g3 = manager.allocate_next_broadcast_generation().unwrap();
        assert!(g2 > g1);
        assert!(g3 > g2);
    }

    /// A persisted counter beyond the network's future-drift bound (e.g. from a past
    /// clock excursion) would make every broadcast invalid at consensus voting, so
    /// allocation must reset it to the current wall clock instead of continuing from it.
    #[tokio::test(flavor = "multi_thread")]
    async fn allocate_next_broadcast_generation_resets_far_future_counter() {
        let (committee, names) = test_committee(4);
        let local = TransactionDenyConfigBuilder::new().build();
        let (manager, _dir) =
            manager_with(names[0], local, PeerDenySyncConfig::default(), committee);

        let poisoned = u64::MAX - 1;
        manager
            .perpetual
            .last_broadcast_deny_generation
            .insert(&(), &poisoned)
            .unwrap();

        let generation = manager.allocate_next_broadcast_generation().unwrap();
        let now_ms = AuthorityState::unixtime_now_ms();
        assert!(
            generation <= now_ms + SharedTransactionDenyConfig::MAX_GENERATION_FUTURE_DRIFT_MS,
            "generation {generation} not reset below the future-drift bound",
        );
        // Monotonicity resumes from the reset value.
        assert!(manager.allocate_next_broadcast_generation().unwrap() > generation);
    }

    /// `build_share_message` is the single chokepoint for outgoing broadcasts: it
    /// rejects rules the consensus validator would otherwise reject downstream.
    #[tokio::test(flavor = "multi_thread")]
    async fn build_share_message_enforces_share_limit() {
        let (committee, names) = test_committee(4);
        let (manager, _dir) = manager_with(
            names[0],
            TransactionDenyConfigBuilder::new().build(),
            PeerDenySyncConfig::default(),
            committee,
        );

        // Within-limit rules and a withdrawal both build fine.
        assert!(
            manager
                .build_share_message(Some(rules_with_objects(&[1])), true)
                .is_ok()
        );
        assert!(manager.build_share_message(None, true).is_ok());

        // A zkLogin provider name past the per-string limit makes the rules
        // unshareable, so the build is rejected.
        let oversized = TransactionDenyRules {
            zklogin_disabled_providers: std::iter::once(
                "x".repeat(TransactionDenyRules::MAX_ZKLOGIN_PROVIDER_LENGTH + 1),
            )
            .collect(),
            ..Default::default()
        };
        assert!(manager.build_share_message(Some(oversized), true).is_err());
    }

    /// Rules whose V1 encoding is exactly at the byte limit are shareable as V1, though their
    /// V2 encoding is one byte over, because receivers check the encoding they receive.
    #[tokio::test(flavor = "multi_thread")]
    async fn share_limits_apply_to_the_sent_encoding() {
        let limit = TransactionDenyRules::MAX_SHARE_SERIALIZED_BYTES as usize;
        let v1_size = |rules: &TransactionDenyRules| {
            bcs::serialized_size(&TransactionDenyRulesV1::from_rules_lossy(rules.clone())).unwrap()
        };
        let mut rules = TransactionDenyRules::default();
        let width = TransactionDenyRules::MAX_ZKLOGIN_PROVIDER_LENGTH;
        while limit - v1_size(&rules) > 2 * width {
            let i = rules.zklogin_disabled_providers.len();
            rules
                .zklogin_disabled_providers
                .insert(format!("{i:0>width$}"));
        }
        // Two providers of distinct letters fill the remainder exactly.
        let remaining = limit - v1_size(&rules);
        // Each provider adds its length plus a length prefix of at most two bytes, and the
        // set's count prefix can grow by one byte.
        let fill = (1..=width)
            .rev()
            .flat_map(|a| (remaining.saturating_sub(a + 5)..=remaining - a).map(move |b| (a, b)))
            .filter(|(_, b)| (1..=width).contains(b))
            .find_map(|(a, b)| {
                let mut candidate = rules.clone();
                candidate.zklogin_disabled_providers.insert("x".repeat(a));
                candidate.zklogin_disabled_providers.insert("y".repeat(b));
                (v1_size(&candidate) == limit).then_some(candidate)
            })
            .unwrap_or_else(|| panic!("no fill for {remaining} bytes"));
        assert_eq!(v1_size(&fill), limit);

        assert!(check_share_limits(&fill, false).is_ok());
        assert!(check_share_limits(&fill, true).is_err());
        let v1 = SharedTransactionDenyConfig::V1(SharedTransactionDenyConfigV1 {
            authority: AuthorityName::ZERO,
            generation: 1,
            rules: Some(TransactionDenyRulesV1::from_rules_lossy(fill.clone())),
        });
        assert!(v1.check_share_limits().is_ok());
        let v2 = SharedTransactionDenyConfig::V2(SharedTransactionDenyConfigV2 {
            authority: AuthorityName::ZERO,
            generation: 1,
            rules: Some(fill),
        });
        assert!(v2.check_share_limits().is_err());
    }

    /// Persisted votes and blocks from older binaries encode V1 as variant 0, so the variant
    /// indices must not change.
    #[test]
    fn shared_deny_config_variant_indices() {
        let v1 = SharedTransactionDenyConfigV1 {
            authority: AuthorityName::ZERO,
            generation: 1,
            rules: Some(TransactionDenyRulesV1::from_rules_lossy(
                rules_with_objects(&[1]),
            )),
        };
        let v2 = SharedTransactionDenyConfigV2 {
            authority: AuthorityName::ZERO,
            generation: 1,
            rules: Some(rules_with_objects(&[1])),
        };
        assert_eq!(
            bcs::to_bytes(&SharedTransactionDenyConfig::V1(v1.clone())).unwrap(),
            [vec![0], bcs::to_bytes(&v1).unwrap()].concat()
        );
        assert_eq!(
            bcs::to_bytes(&SharedTransactionDenyConfig::V2(v2.clone())).unwrap(),
            [vec![1], bcs::to_bytes(&v2).unwrap()].concat()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn build_share_message_omits_signature_schemes_from_v1() {
        let (committee, names) = test_committee(4);
        let (manager, _dir) = manager_with(
            names[0],
            TransactionDenyConfigBuilder::new().build(),
            PeerDenySyncConfig::default(),
            committee,
        );
        let build_v1 = |rules| match manager.build_share_message(Some(rules), false).unwrap() {
            SharedTransactionDenyConfig::V1(msg) => msg.rules,
            msg => panic!("expected V1, got {msg:?}"),
        };
        let schemes_only = TransactionDenyRules {
            denied_signature_schemes: [SignatureScheme::Secp256r1.into()].into(),
            ..Default::default()
        };

        // The omitted scheme does not count toward the entry limit.
        let objects = TransactionDenyRules {
            object_deny_list: (0..TransactionDenyRules::MAX_SHARE_ENTRIES)
                .map(|_| ObjectID::random())
                .collect(),
            ..Default::default()
        };
        let mut objects_and_scheme = objects.clone();
        objects_and_scheme.merge(&schemes_only);
        assert_eq!(
            build_v1(objects_and_scheme).map(TransactionDenyRules::from),
            Some(objects)
        );

        // With nothing left to share, the message is a withdrawal.
        assert_eq!(build_v1(schemes_only), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_sync_config_is_rejected() {
        let (committee, names) = test_committee(4);
        let (_dir, perpetual) = open_perpetual();
        let registry = Registry::new();
        // Threshold out of range.
        let bad = PeerDenySyncConfig {
            rulesets: vec![prelisted(
                "c",
                rules_with_objects(&[1]),
                ValidatorEligibility::default(),
                150,
            )],
            ..Default::default()
        };
        assert!(
            TransactionDenyConfigManager::new(
                names[0],
                TransactionDenyConfigBuilder::new().build(),
                bad,
                committee,
                perpetual,
                &registry,
            )
            .is_err()
        );
    }
}
