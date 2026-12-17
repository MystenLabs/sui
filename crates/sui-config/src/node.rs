// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0
use crate::Config;
use crate::certificate_deny_config::CertificateDenyConfig;
use crate::genesis;
use crate::object_storage_config::ObjectStoreConfig;
use crate::p2p::P2pConfig;
use crate::transaction_deny_config::{PeerDenySyncConfig, TransactionDenyConfig};
use crate::validator_client_monitor_config::ValidatorClientMonitorConfig;
use crate::verifier_signing_config::VerifierSigningConfig;
use anyhow::Result;
use consensus_config::Parameters as ConsensusParameters;
use fastcrypto::encoding::{Base64, Encoding};
use fastcrypto::traits::EncodeDecodeBase64;
use fastcrypto_pq::fndsa512::FNDSA512KeyPair;
use mysten_common::fatal;
use nonzero_ext::nonzero;
use once_cell::sync::OnceCell;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use sui_keys::keypair_file::{read_authority_keypair_from_file, read_keypair_from_file};
use sui_types::base_types::{ObjectID, SuiAddress};
use sui_types::committee::EpochId;
use sui_types::crypto::AuthorityPublicKeyBytes;
use sui_types::crypto::KeypairTraits;
use sui_types::crypto::NetworkKeyPair;
use sui_types::crypto::SuiKeyPair;
use sui_types::crypto::VALIDATOR_MLDSA44_FLAG;
use sui_types::messages_checkpoint::CheckpointSequenceNumber;
use sui_types::node_role::{FullNodeSyncMode, NodeRole};
use sui_types::sui_system_state::validator_pq_pubkey::Ed25519FnDsa512KeyPair;
use sui_types::supported_protocol_versions::{Chain, SupportedProtocolVersions};
use sui_types::traffic_control::{PolicyConfig, RemoteFirewallConfig};
use zeroize::Zeroizing;

use sui_types::crypto::{AccountKeyPair, AuthorityKeyPair, get_key_pair_from_rng};
use sui_types::multiaddr::Multiaddr;
use tracing::info;

// Default max number of concurrent requests served
pub const DEFAULT_GRPC_CONCURRENCY_LIMIT: usize = 20000000000;

/// Default gas price of 100 Mist
pub const DEFAULT_VALIDATOR_GAS_PRICE: u64 = sui_types::transaction::DEFAULT_VALIDATOR_GAS_PRICE;

/// Default commission rate of 2%
pub const DEFAULT_COMMISSION_RATE: u64 = 200;

/// The type of funds withdraw scheduler to use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FundsWithdrawSchedulerType {
    Naive,
    #[default]
    Eager,
}

#[serde_as]
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct NodeConfig {
    #[serde(default = "default_authority_key_pair")]
    pub protocol_key_pair: AuthorityKeyPairWithPath,
    /// The key that signs this node's consensus blocks: an Ed25519 key, or an Ed25519 +
    /// FN-DSA-512 key. The node signs with the FN-DSA-512 half only in an epoch in which that
    /// key is on record for the validator.
    #[serde(default = "default_worker_key_pair")]
    pub worker_key_pair: WorkerKeyPairWithPath,
    #[serde(default = "default_key_pair")]
    pub account_key_pair: KeyPairWithPath,
    #[serde(default = "default_key_pair")]
    pub network_key_pair: KeyPairWithPath,
    /// Post-quantum key that goes with `network-key-pair`. Keep it as safe as that key: with it,
    /// anyone who has seen this node's post-quantum cert can connect as this node wherever that
    /// cert is taken. Replacing it here doesn't revoke the old one. Until peers record this key,
    /// rotating `network-key-pair` on chain does. Once they do, registering a new key with
    /// `sui validator update-metadata pq-network-pub-key` does. P2p peers take a replaced key for
    /// one more epoch, unless `network-key-pair` is rotated at the same epoch change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq_network_key: Option<PqNetworkKeyWithPath>,
    /// Second post-quantum key, set to rotate `pq-network-key` on the p2p network. Set it before
    /// the new key is registered on chain. The node shows the key that is on record for it, and
    /// moves to the new one by itself in the epoch in which the new key takes effect. A node
    /// that is more than half an epoch late, or has neither key on record, tries its other key too
    /// if it cannot reach the committee.
    /// If the epoch closes early and peers refuse the node, restart it with the new key as its only
    /// key. After that epoch, make the new key the `pq-network-key` and remove it here.
    ///
    /// Consensus shows whichever of the two keys is on record for the node in each epoch, and
    /// takes no replaced key. A node restored from a database older than a rotation replays
    /// epochs in which the old key is on record, and warns of a key mismatch for each of them
    /// unless the old key is still configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_pq_network_key: Option<PqNetworkKeyWithPath>,

    pub db_path: PathBuf,
    #[serde(default = "default_grpc_address")]
    pub network_address: Multiaddr,
    /// Deprecated: set `rpc.http-address` instead, which takes precedence. A
    /// fullnode whose config sets neither listens on `0.0.0.0:9000`. The key
    /// keeps its historical name from when the JSON-RPC service was also
    /// served on this address. Validators do not use it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_rpc_address: Option<SocketAddr>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpc: Option<crate::RpcConfig>,

    #[serde(default = "default_metrics_address")]
    pub metrics_address: SocketAddr,
    #[serde(default = "default_admin_interface_port")]
    pub admin_interface_port: u16,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub consensus_config: Option<ConsensusConfig>,

    /// The sync mode for full nodes.
    /// When `None` is provided and this is a full node then the default is used which is `StateSyncOnly`.
    /// For validator nodes this is expected to be `None`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fullnode_sync_mode: Option<FullNodeSyncMode>,

    #[serde(default)]
    pub grpc_load_shed: Option<bool>,

    #[serde(default = "default_concurrency_limit")]
    pub grpc_concurrency_limit: Option<usize>,

    #[serde(default)]
    pub p2p_config: P2pConfig,

    pub genesis: Genesis,

    #[serde(default = "default_authority_store_pruning_config")]
    pub authority_store_pruning_config: AuthorityStorePruningConfig,

    /// Size of the broadcast channel used for notifying other systems of end of epoch.
    ///
    /// If unspecified, this will default to `128`.
    #[serde(default = "default_end_of_epoch_broadcast_channel_capacity")]
    pub end_of_epoch_broadcast_channel_capacity: usize,

    #[serde(default)]
    pub checkpoint_executor_config: CheckpointExecutorConfig,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<MetricsConfig>,

    /// In a `sui-node` binary, this is set to SupportedProtocolVersions::SYSTEM_DEFAULT
    /// in sui-node/src/main.rs. It is present in the config so that it can be changed by tests in
    /// order to test protocol upgrades.
    #[serde(skip)]
    pub supported_protocol_versions: Option<SupportedProtocolVersions>,

    #[serde(default)]
    pub db_checkpoint_config: DBCheckpointConfig,

    #[serde(default)]
    pub expensive_safety_check_config: ExpensiveSafetyCheckConfig,

    #[serde(default)]
    pub transaction_deny_config: TransactionDenyConfig,

    /// Configuration for sharing recommended `TransactionDenyConfig` settings with allowlisted
    /// peers via consensus. Off by default; the empty allowlist + both flags = false means
    /// no behavior change versus prior versions.
    #[serde(default)]
    pub peer_deny_sync_config: PeerDenySyncConfig,

    /// Whether dev-inspect transaction execution is disabled on this node.
    #[serde(default)]
    pub dev_inspect_disabled: bool,

    #[serde(default)]
    pub certificate_deny_config: CertificateDenyConfig,

    #[serde(default)]
    pub state_debug_dump_config: StateDebugDumpConfig,

    #[serde(default)]
    pub state_archive_read_config: Vec<StateArchiveConfig>,

    #[serde(default)]
    pub state_snapshot_write_config: StateSnapshotConfig,

    #[serde(default = "default_jwk_fetch_interval_seconds")]
    pub jwk_fetch_interval_seconds: u64,

    #[serde(default = "default_zklogin_oauth_providers")]
    pub zklogin_oauth_providers: BTreeMap<Chain, BTreeSet<String>>,

    #[serde(default = "default_authority_overload_config")]
    pub authority_overload_config: AuthorityOverloadConfig,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_with_range: Option<RunWithRange>,

    // For killswitch use None
    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_traffic_controller_policy_config"
    )]
    pub policy_config: Option<PolicyConfig>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub firewall_config: Option<RemoteFirewallConfig>,

    #[serde(default)]
    pub execution_cache: ExecutionCacheConfig,

    // step 1 in removing the old state accumulator
    #[serde(skip)]
    #[serde(default = "bool_true")]
    pub state_accumulator_v2: bool,

    /// The type of funds withdraw scheduler to use.
    /// Default is Eager. Not exposed to file configuration.
    #[serde(skip)]
    #[serde(default)]
    pub funds_withdraw_scheduler_type: FundsWithdrawSchedulerType,

    #[serde(default = "bool_true")]
    pub enable_soft_bundle: bool,

    /// Whether the simulate API restricts returned transactions to this node's preferred
    /// proposers (`TransactionExpiration::Validity`). Enabled by default. When it is false,
    /// simulate falls back to `ValidDuring`, or no expiration for coin-paid transactions.
    #[serde(default = "bool_true")]
    pub enable_simulate_allowed_proposers: bool,

    /// Lets an operator disable staggered submission on this node. The
    /// `staggered_submission_signal` protocol flag controls the network-wide rollout.
    /// Staggering runs only when both are enabled. When this is false, the signal is
    /// still computed and logged but never turns staggering on.
    #[serde(default = "bool_true")]
    pub enable_staggered_submission_signal: bool,

    #[serde(default)]
    pub verifier_signing_config: VerifierSigningConfig,

    /// If a value is set, it determines if writes to DB can stall, which can halt the whole process.
    /// By default, write stall is enabled on validators but not on fullnodes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_db_write_stall: Option<bool>,

    /// If set, determines whether database writes are synced to disk (fsync).
    /// Provides stronger durability at the cost of write performance.
    /// Falls back to SUI_DB_SYNC_TO_DISK env var if not set. Default: disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_db_sync_to_disk: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_time_observer_config: Option<ExecutionTimeObserverConfig>,

    /// Window (ms) during which a given transaction is allowed into consensus at most once, to
    /// suppress duplicate resubmissions. Defaults to 1000ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_submission_dedup_window_ms: Option<u64>,

    /// Allow overriding the chain for testing purposes. For instance, it allows you to
    /// create a test network that believes it is mainnet or testnet. Attempting to
    /// override this value on production networks will result in an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chain_override_for_testing: Option<Chain>,

    /// Configuration for validator client monitoring from the client perspective.
    /// When enabled, tracks client-observed performance metrics for validators.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validator_client_monitor_config: Option<ValidatorClientMonitorConfig>,

    /// Fork recovery configuration for handling validator equivocation after forks
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork_recovery: Option<ForkRecoveryConfig>,

    /// Configuration for the transaction driver.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction_driver_config: Option<TransactionDriverConfig>,

    /// Consensus pulls transactions directly from a validator-side pool instead of
    /// the admission-queue drain thread pushing them. Enabled by default; this takes
    /// precedence over `authority_overload_config.admission_queue_enabled`.
    #[serde(default)]
    pub consensus_transaction_pool: ConsensusTransactionPoolConfig,

    /// Configuration for congestion tracker binary logging.
    /// When set, enables per-commit binary logs of congestion tracker state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub congestion_log: Option<CongestionLogConfig>,

    /// Configuration for the trusted peer address prober.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address_prober: Option<AddressProberConfig>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct TransactionDriverConfig {
    /// The list of validators that are allowed to submit MFP transactions to (via the transaction driver).
    /// Each entry is a validator display name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_submission_validators: Vec<String>,

    /// The list of validators that are blocked from submitting block transactions to (via the transaction driver).
    /// Each entry is a validator display name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_submission_validators: Vec<String>,

    /// Enable early transaction validation before submission to consensus.
    /// This checks for non-retriable errors (like old object versions) and rejects
    /// transactions early to provide fast feedback to clients.
    /// Note: Currently used in TransactionOrchestrator, but may be moved to TransactionDriver in future.
    #[serde(default = "bool_true")]
    pub enable_early_validation: bool,
}

impl Default for TransactionDriverConfig {
    fn default() -> Self {
        Self {
            allowed_submission_validators: vec![],
            blocked_submission_validators: vec![],
            enable_early_validation: true,
        }
    }
}

/// The consensus transaction pool caps the serialized bytes of queued user-lane entries
/// at this value when `max_pending_user_bytes` is unset.
pub const DEFAULT_MAX_PENDING_USER_BYTES: u64 = 256 * 1024 * 1024;

/// Staggered (held) submissions may occupy this percentage of the consensus transaction
/// pool's user-lane capacities when `staggered-held-quota-percent` is unset.
pub const DEFAULT_STAGGERED_HELD_QUOTA_PERCENT: u8 = 75;

/// Fastlane entries may occupy this percentage of the consensus transaction pool's
/// user-lane capacities when `priority-submission.fastlane-quota-percent` is unset.
pub const DEFAULT_FASTLANE_QUOTA_PERCENT: u8 = 50;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct ConsensusTransactionPoolConfig {
    /// Set false to fall back to the push-based admission queue.
    #[serde(default = "bool_true")]
    pub enabled: bool,

    /// Maximum queued user-lane entries. A soft bundle counts as one entry,
    /// matching the existing admission queue. Defaults to the consensus
    /// `max_pending_transactions` setting.
    pub max_pending_transactions: Option<usize>,

    /// Set false to disable the rate limit on proposed user transaction bytes.
    #[serde(default = "bool_true")]
    pub rate_limit_user_bytes: bool,

    /// Rate limit on serialized user transaction bytes this validator proposes,
    /// as a token bucket that holds one second of budget or one full block,
    /// whichever is larger. System transactions are not limited. Defaults to
    /// two maximum-size blocks per second (`max_transactions_in_block_bytes`).
    /// Must be greater than zero.
    pub max_user_bytes_per_second: Option<u64>,

    /// Drop user-lane entries that have waited at least this many seconds,
    /// bounding how long a transaction sits in the pool rather than only how many
    /// are queued. Defaults to 60 seconds when unset or `~`; 0 disables expiry.
    /// A value below the longest staggered-submission hold (about 5 seconds)
    /// expires held entries before this validator can propose them.
    pub max_queue_age_secs: Option<u64>,

    /// Cap on the total serialized bytes of queued user-lane entries, enforced
    /// alongside `max_pending_transactions`. Entries are evicted lowest gas price
    /// first to stay within it, and fastlane entries are evicted only by higher-priced
    /// fastlane entries. Defaults to 256 MiB when unset; 0 disables the cap.
    /// A non-zero value below `max_transactions_in_block_bytes` is raised to it, so
    /// that a maximum-size bundle can always be admitted to an empty queue.
    pub max_pending_user_bytes: Option<u64>,

    /// Percentage of `max_pending_transactions` and of `max_pending_user_bytes` that
    /// staggered (held) submissions may occupy. Held submissions over the quota are
    /// refused with a retriable error. The rest of the capacity stays available for
    /// submissions that this validator proposes without a hold, which cannot evict held
    /// entries at the same gas price. Defaults to 75. Must be between 1 and 100.
    pub staggered_held_quota_percent: Option<u8>,

    /// Controls which senders' transactions get fastlane priority, which places them ahead of
    /// every regular entry in the user lane.
    #[serde(default, skip_serializing_if = "PrioritySubmissionConfig::is_default")]
    pub priority_submission: PrioritySubmissionConfig,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct PrioritySubmissionConfig {
    /// Senders whose transactions get fastlane priority in this validator's transaction pool:
    /// they are queued ahead of every regular transaction, regardless of gas price, and are
    /// ordered by gas price among themselves. A submission group (one transaction of a batch,
    /// or a whole soft bundle) gets fastlane priority only when every transaction in it is
    /// sent by one of these addresses. Transaction signatures are verified before this
    /// check, so the sender is authenticated. Other groups, and every group when the set is
    /// empty (the default), get regular priority and are ordered by gas price. Fastlane
    /// priority affects only this validator's pool: its proposal order, and which regular
    /// entries it evicts or refuses when full. It does not affect ordering after consensus.
    /// Staggered submission holds or rejects a fastlane group as it does any other group
    /// that does not name its allowed proposers, so outside the group's paid proposer slots
    /// this validator proposes it only after the hold. An allowed sender avoids the hold by
    /// naming its allowed proposers, or by paying enough gas for more paid proposer slots.
    #[serde(default)]
    pub allowed_senders: BTreeSet<SuiAddress>,

    /// Percentage of `max_pending_transactions` and of `max_pending_user_bytes` that
    /// fastlane entries may occupy. A submission from allowed senders that would exceed the
    /// quota evicts the lowest-priced fastlane entries below its gas price until it fits, and
    /// gets regular priority when it cannot fit. A submission that replaces a queued fastlane
    /// entry by outbidding it for a gas object does not count that entry. One fastlane entry is
    /// always allowed. Held staggered entries are counted. Entries out with the proposer are
    /// not counted, so a dropped proposal can push fastlane entries over the quota by up to one
    /// block's worth. At 100% the lane's capacities are the only bound.
    /// The quota bounds queued fastlane entries only: `take()` proposes fastlane entries first,
    /// so traffic from allowed senders at or above this validator's proposal rate can fill
    /// every proposal and starve regular entries. List only senders whose traffic is well below
    /// that rate.
    /// Defaults to 50. Must be between 1 and 100.
    pub fastlane_quota_percent: Option<u8>,
}

impl PrioritySubmissionConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn fastlane_quota_percent(&self) -> u8 {
        self.fastlane_quota_percent
            .unwrap_or(DEFAULT_FASTLANE_QUOTA_PERCENT)
    }
}

impl Default for ConsensusTransactionPoolConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_pending_transactions: None,
            rate_limit_user_bytes: true,
            max_user_bytes_per_second: None,
            max_queue_age_secs: None,
            max_pending_user_bytes: None,
            staggered_held_quota_percent: None,
            priority_submission: PrioritySubmissionConfig::default(),
        }
    }
}

impl ConsensusTransactionPoolConfig {
    pub fn max_pending_transactions(&self, consensus_config: &ConsensusConfig) -> usize {
        self.max_pending_transactions
            .unwrap_or_else(|| consensus_config.max_pending_transactions())
    }

    pub fn max_user_bytes_per_second(&self, max_transactions_in_block_bytes: u64) -> Option<u64> {
        self.rate_limit_user_bytes.then(|| {
            self.max_user_bytes_per_second
                .unwrap_or(max_transactions_in_block_bytes.saturating_mul(2))
        })
    }

    pub const MIN_RECOMMENDED_MAX_QUEUE_AGE: Duration = Duration::from_secs(10);

    pub fn max_queue_age(&self) -> Option<Duration> {
        match self.max_queue_age_secs {
            Some(0) => None,
            Some(secs) => Some(Duration::from_secs(secs)),
            None => Some(Duration::from_secs(60)),
        }
    }

    pub fn max_pending_user_bytes(&self) -> Option<u64> {
        match self.max_pending_user_bytes {
            Some(0) => None,
            Some(bytes) => Some(bytes),
            None => Some(DEFAULT_MAX_PENDING_USER_BYTES),
        }
    }

    pub fn staggered_held_quota_percent(&self) -> u8 {
        self.staggered_held_quota_percent
            .unwrap_or(DEFAULT_STAGGERED_HELD_QUOTA_PERCENT)
    }

    /// Checked at node startup. The pool is built at the start of each validator epoch, so
    /// an invalid value found there would crash the node during reconfiguration.
    pub fn validate(&self) -> anyhow::Result<()> {
        let percent = self.staggered_held_quota_percent();
        anyhow::ensure!(
            (1..=100).contains(&percent),
            "consensus-transaction-pool.staggered-held-quota-percent ({percent}) must be between 1 and 100",
        );
        let percent = self.priority_submission.fastlane_quota_percent();
        anyhow::ensure!(
            (1..=100).contains(&percent),
            "consensus-transaction-pool.priority-submission.fastlane-quota-percent ({percent}) must be between 1 and 100",
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct CongestionLogConfig {
    pub path: PathBuf,
    #[serde(default = "default_congestion_log_max_file_size")]
    pub max_file_size: u64,
    #[serde(default = "default_congestion_log_max_files")]
    pub max_files: u32,
}

fn default_congestion_log_max_file_size() -> u64 {
    100 * 1024 * 1024 // 100MB
}

fn default_congestion_log_max_files() -> u32 {
    10
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ForkCrashBehavior {
    /// On a detected fork, clear the local fork state and re-execute against the canonical
    /// certified checkpoint. Recovery only proceeds when (1) the fork was recorded by a
    /// different binary version than the one now running — the binary that forked would
    /// deterministically fork again, so the node halts until a corrected binary is deployed —
    /// and (2) a certified checkpoint covering the forked checkpoint or transaction is verified
    /// in the local store — proof that the network already sealed the canonical outcome, so
    /// re-deriving cannot equivocate on an undecided result. Forks failing either condition
    /// halt the node awaiting a new binary or operator intervention.
    #[serde(rename = "recover-once-per-version")]
    #[default]
    RecoverOncePerVersion,

    /// Halt at startup awaiting operator intervention (e.g. supplying
    /// canonical checkpoint digests).
    #[serde(rename = "await-fork-recovery")]
    AwaitForkRecovery,

    /// Return an error instead of halting. This is primarily for testing.
    #[serde(rename = "return-error")]
    ReturnError,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct ForkRecoveryConfig {
    /// Map of transaction digest to effects digest overrides
    /// Used to repoint transactions to correct effects after a fork
    #[serde(default)]
    pub transaction_overrides: BTreeMap<String, String>,

    /// Map of checkpoint sequence number to checkpoint digest overrides
    /// On node start, if we have a locally computed checkpoint with a
    /// digest mismatch with this table, we will clear any associated local state.
    #[serde(default)]
    pub checkpoint_overrides: BTreeMap<u64, String>,

    /// Behavior when a fork is detected after recovery attempts
    #[serde(default)]
    pub fork_crash_behavior: ForkCrashBehavior,
}

/// Configuration for the address prober: a background task on validators that periodically
/// checks whether trusted peers' advertised P2P and consensus addresses are connectable
/// and reports the results as Prometheus metrics.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct AddressProberConfig {
    /// Whether the prober runs.
    ///
    /// If unspecified, this defaults to `true`.
    pub enabled: Option<bool>,

    /// How often to re-probe an address that was reachable on its last probe.
    ///
    /// If unspecified, this defaults to 1 hour.
    pub good_interval: Option<Duration>,

    /// How often to re-probe an address that failed its last probe — should be frequently enough
    /// to confirm a sustained failure and to promptly notice a fix.
    ///
    /// If unspecified, this defaults to 1 minute.
    pub failed_interval: Option<Duration>,

    /// Number of consecutive failed probes before a peer/endpoint/source's connectability gauge
    /// flips to 0 (smooths out transient blips).
    ///
    /// If unspecified, this defaults to `3`.
    pub failure_threshold: Option<u32>,

    /// Maximum number of address probes in flight at once.
    ///
    /// If unspecified, this defaults to `16`.
    pub concurrency: Option<usize>,

    /// Per-probe timeout for the consensus connect (the P2P probe uses anemo's connect timeout).
    ///
    /// If unspecified, this defaults to 10 seconds.
    pub consensus_probe_timeout: Option<Duration>,
}

impl AddressProberConfig {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub fn good_interval(&self) -> Duration {
        self.good_interval.unwrap_or(Duration::from_secs(60 * 60))
    }

    pub fn failed_interval(&self) -> Duration {
        self.failed_interval.unwrap_or(Duration::from_secs(60))
    }

    pub fn failure_threshold(&self) -> u32 {
        self.failure_threshold.unwrap_or(3)
    }

    pub fn concurrency(&self) -> usize {
        self.concurrency.unwrap_or(16)
    }

    pub fn consensus_probe_timeout(&self) -> Duration {
        self.consensus_probe_timeout
            .unwrap_or(Duration::from_secs(10))
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.failed_interval() <= self.good_interval(),
            "address prober failed_interval ({:?}) must be <= good_interval ({:?})",
            self.failed_interval(),
            self.good_interval(),
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct ExecutionTimeObserverConfig {
    /// Size of the channel used for buffering local execution time observations.
    ///
    /// If unspecified, this will default to `1_024`.
    pub observation_channel_capacity: Option<NonZeroUsize>,

    /// Size of the LRU cache used for storing local execution time observations.
    ///
    /// If unspecified, this will default to `10_000`.
    pub observation_cache_size: Option<NonZeroUsize>,

    /// Size of the channel used for buffering object debt updates from consensus handler.
    ///
    /// If unspecified, this will default to `128`.
    pub object_debt_channel_capacity: Option<NonZeroUsize>,

    /// Size of the LRU cache used for tracking object utilization.
    ///
    /// If unspecified, this will default to `50_000`.
    pub object_utilization_cache_size: Option<NonZeroUsize>,

    /// If true, the execution time observer will report per-object utilization metrics
    /// with full object IDs. When set, the metric can have a high cardinality, so this
    /// should not be used except in controlled tests where there are a small number of
    /// objects.
    ///
    /// If false, object utilization is reported using hash(object_id) % 32 as the key,
    /// which still allows observation of utilization when there are small numbers of
    /// over-utilized objects.
    ///
    /// If unspecified, this will default to `false`.
    pub report_object_utilization_metric_with_full_id: Option<bool>,

    /// Map from object ID to a human-readable name. Utilization of each listed object is
    /// reported in the `epoch_execution_time_observer_tracked_object_utilization` metric,
    /// labeled with both the full object ID and the name, regardless of whether the object
    /// has ever been overutilized. This does not affect the bucketed per-object
    /// utilization metric.
    ///
    /// Use this to precisely monitor a small number of known hot objects without enabling
    /// `report_object_utilization_metric_with_full_id`.
    ///
    /// If unspecified, this will default to an empty map.
    pub object_utilization_metric_tracked_ids: Option<BTreeMap<ObjectID, String>>,

    /// Unless target object utilization is exceeded by at least this amount, no observation
    /// will be shared with consensus.
    ///
    /// If unspecified, this will default to `500` milliseconds.
    pub observation_sharing_object_utilization_threshold: Option<Duration>,

    /// Unless the current local observation differs from the last one we shared by at least this
    /// percentage, no observation will be shared with consensus.
    ///
    /// If unspecified, this will default to `0.1`.
    pub observation_sharing_diff_threshold: Option<f64>,

    /// Minimum interval between sharing multiple observations of the same key.
    ///
    /// If unspecified, this will default to `5` seconds.
    pub observation_sharing_min_interval: Option<Duration>,

    /// Global per-second rate limit for sharing observations. This is a safety valve and
    /// should not trigger during normal operation.
    ///
    /// If unspecified, this will default to `10` observations per second.
    pub observation_sharing_rate_limit: Option<NonZeroU32>,

    /// Global burst limit for sharing observations.
    ///
    /// If unspecified, this will default to `100` observations.
    pub observation_sharing_burst_limit: Option<NonZeroU32>,

    /// Whether to use gas price weighting in execution time estimates.
    /// When enabled, samples with higher gas prices have more influence on the
    /// execution time estimates, providing protection against volume-based
    /// manipulation attacks.
    ///
    /// If unspecified, this will default to `false`.
    pub enable_gas_price_weighting: Option<bool>,

    /// Size of the weighted moving average window for execution time observations.
    /// This determines how many recent observations are kept in the weighted moving average
    /// calculation for each execution time observation key.
    /// Note that this is independent of the window size for the simple moving average.
    ///
    /// If unspecified, this will default to `20`.
    pub weighted_moving_average_window_size: Option<usize>,

    /// Whether to inject synthetic execution time for testing in simtest.
    /// When enabled, synthetic timings will be generated for execution time observations
    /// to enable deterministic testing of congestion control features.
    ///
    /// If unspecified, this will default to `false`.
    #[cfg(msim)]
    pub inject_synthetic_execution_time: Option<bool>,
}

impl ExecutionTimeObserverConfig {
    pub fn observation_channel_capacity(&self) -> NonZeroUsize {
        self.observation_channel_capacity
            .unwrap_or(nonzero!(1_024usize))
    }

    pub fn observation_cache_size(&self) -> NonZeroUsize {
        self.observation_cache_size.unwrap_or(nonzero!(10_000usize))
    }

    pub fn object_debt_channel_capacity(&self) -> NonZeroUsize {
        self.object_debt_channel_capacity
            .unwrap_or(nonzero!(128usize))
    }

    pub fn object_utilization_cache_size(&self) -> NonZeroUsize {
        self.object_utilization_cache_size
            .unwrap_or(nonzero!(50_000usize))
    }

    pub fn report_object_utilization_metric_with_full_id(&self) -> bool {
        self.report_object_utilization_metric_with_full_id
            .unwrap_or(false)
    }

    pub fn object_utilization_metric_tracked_ids(&self) -> impl Iterator<Item = (&ObjectID, &str)> {
        self.object_utilization_metric_tracked_ids
            .iter()
            .flatten()
            .map(|(id, name)| (id, name.as_str()))
    }

    pub fn observation_sharing_object_utilization_threshold(&self) -> Duration {
        self.observation_sharing_object_utilization_threshold
            .unwrap_or(Duration::from_millis(500))
    }

    pub fn observation_sharing_diff_threshold(&self) -> f64 {
        self.observation_sharing_diff_threshold.unwrap_or(0.1)
    }

    pub fn observation_sharing_min_interval(&self) -> Duration {
        self.observation_sharing_min_interval
            .unwrap_or(Duration::from_secs(5))
    }

    pub fn observation_sharing_rate_limit(&self) -> NonZeroU32 {
        self.observation_sharing_rate_limit
            .unwrap_or(nonzero!(10u32))
    }

    pub fn observation_sharing_burst_limit(&self) -> NonZeroU32 {
        self.observation_sharing_burst_limit
            .unwrap_or(nonzero!(100u32))
    }

    pub fn enable_gas_price_weighting(&self) -> bool {
        self.enable_gas_price_weighting.unwrap_or(false)
    }

    pub fn weighted_moving_average_window_size(&self) -> usize {
        self.weighted_moving_average_window_size.unwrap_or(20)
    }

    #[cfg(msim)]
    pub fn inject_synthetic_execution_time(&self) -> bool {
        self.inject_synthetic_execution_time.unwrap_or(false)
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionCacheConfig {
    PassthroughCache,
    WritebackCache {
        /// Maximum number of entries in each cache. (There are several different caches).
        /// If None, the default of 10000 is used.
        max_cache_size: Option<u64>,

        package_cache_size: Option<u64>, // defaults to 1000

        object_cache_size: Option<u64>, // defaults to max_cache_size
        marker_cache_size: Option<u64>, // defaults to object_cache_size
        object_by_id_cache_size: Option<u64>, // defaults to object_cache_size

        transaction_cache_size: Option<u64>, // defaults to max_cache_size
        executed_effect_cache_size: Option<u64>, // defaults to transaction_cache_size
        effect_cache_size: Option<u64>,      // defaults to executed_effect_cache_size

        events_cache_size: Option<u64>, // defaults to transaction_cache_size

        transaction_objects_cache_size: Option<u64>, // defaults to 1000

        /// Number of uncommitted transactions at which to pause consensus handler.
        backpressure_threshold: Option<u64>,

        /// Number of uncommitted transactions at which to refuse new transaction
        /// submissions. Defaults to backpressure_threshold if unset.
        backpressure_threshold_for_rpc: Option<u64>,
    },
}

impl Default for ExecutionCacheConfig {
    fn default() -> Self {
        ExecutionCacheConfig::WritebackCache {
            max_cache_size: None,
            backpressure_threshold: None,
            backpressure_threshold_for_rpc: None,
            package_cache_size: None,
            object_cache_size: None,
            marker_cache_size: None,
            object_by_id_cache_size: None,
            transaction_cache_size: None,
            executed_effect_cache_size: None,
            effect_cache_size: None,
            events_cache_size: None,
            transaction_objects_cache_size: None,
        }
    }
}

impl ExecutionCacheConfig {
    pub fn max_cache_size(&self) -> u64 {
        std::env::var("SUI_MAX_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache { max_cache_size, .. } => {
                    max_cache_size.unwrap_or(100000)
                }
            })
    }

    pub fn package_cache_size(&self) -> u64 {
        std::env::var("SUI_PACKAGE_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    package_cache_size, ..
                } => package_cache_size.unwrap_or(1000),
            })
    }

    pub fn object_cache_size(&self) -> u64 {
        std::env::var("SUI_OBJECT_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    object_cache_size, ..
                } => object_cache_size.unwrap_or(self.max_cache_size()),
            })
    }

    pub fn marker_cache_size(&self) -> u64 {
        std::env::var("SUI_MARKER_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    marker_cache_size, ..
                } => marker_cache_size.unwrap_or(self.object_cache_size()),
            })
    }

    pub fn object_by_id_cache_size(&self) -> u64 {
        std::env::var("SUI_OBJECT_BY_ID_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    object_by_id_cache_size,
                    ..
                } => object_by_id_cache_size.unwrap_or(self.object_cache_size()),
            })
    }

    pub fn transaction_cache_size(&self) -> u64 {
        std::env::var("SUI_TRANSACTION_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    transaction_cache_size,
                    ..
                } => transaction_cache_size.unwrap_or(self.max_cache_size()),
            })
    }

    pub fn executed_effect_cache_size(&self) -> u64 {
        std::env::var("SUI_EXECUTED_EFFECT_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    executed_effect_cache_size,
                    ..
                } => executed_effect_cache_size.unwrap_or(self.transaction_cache_size()),
            })
    }

    pub fn effect_cache_size(&self) -> u64 {
        std::env::var("SUI_EFFECT_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    effect_cache_size, ..
                } => effect_cache_size.unwrap_or(self.executed_effect_cache_size()),
            })
    }

    pub fn events_cache_size(&self) -> u64 {
        std::env::var("SUI_EVENTS_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    events_cache_size, ..
                } => events_cache_size.unwrap_or(self.transaction_cache_size()),
            })
    }

    pub fn transaction_objects_cache_size(&self) -> u64 {
        std::env::var("SUI_TRANSACTION_OBJECTS_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    transaction_objects_cache_size,
                    ..
                } => transaction_objects_cache_size.unwrap_or(1000),
            })
    }

    pub fn backpressure_threshold(&self) -> u64 {
        std::env::var("SUI_BACKPRESSURE_THRESHOLD")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    backpressure_threshold,
                    ..
                } => backpressure_threshold.unwrap_or(100_000),
            })
    }

    pub fn backpressure_threshold_for_rpc(&self) -> u64 {
        std::env::var("SUI_BACKPRESSURE_THRESHOLD_FOR_RPC")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| match self {
                ExecutionCacheConfig::PassthroughCache => fatal!("invalid cache config"),
                ExecutionCacheConfig::WritebackCache {
                    backpressure_threshold_for_rpc,
                    ..
                } => backpressure_threshold_for_rpc.unwrap_or(self.backpressure_threshold()),
            })
    }
}

fn default_jwk_fetch_interval_seconds() -> u64 {
    3600
}

pub fn default_zklogin_oauth_providers() -> BTreeMap<Chain, BTreeSet<String>> {
    let mut map = BTreeMap::new();

    // providers that are available on devnet only.
    let experimental_providers = BTreeSet::from([
        "Google".to_string(),
        "Facebook".to_string(),
        "Twitch".to_string(),
        "Kakao".to_string(),
        "Apple".to_string(),
        "Slack".to_string(),
        "TestIssuer".to_string(),
        "TestIssuerKey8192".to_string(),
        "Microsoft".to_string(),
        "KarrierOne".to_string(),
        "Credenza3".to_string(),
        "Playtron".to_string(),
        "Threedos".to_string(),
        "Onefc".to_string(),
        "FanTV".to_string(),
        "Arden".to_string(), // Arden partner
        "AwsTenant-region:eu-west-3-tenant_id:eu-west-3_gGVCx53Es".to_string(), // Trace, external partner
        "EveFrontier".to_string(),
        "TestEveFrontier".to_string(),
        "PtuEveFrontier".to_string(),
        "AwsTenant-region:ap-southeast-1-tenant_id:ap-southeast-1_2QQPyQXDz".to_string(), // Decot, external partner
        "AwsTenant-region:eu-north-1-tenant_id:eu-north-1_Bpct2JyBg".to_string(), // test Gamma Prime, external partner
        "AwsTenant-region:eu-north-1-tenant_id:eu-north-1_4HdQTpt3E".to_string(), // Gamma Prime, external partner
    ]);

    // providers that are available for mainnet and testnet.
    let providers = BTreeSet::from([
        "Google".to_string(),
        "Facebook".to_string(),
        "Twitch".to_string(),
        "Apple".to_string(),
        "KarrierOne".to_string(),
        "Credenza3".to_string(),
        "Playtron".to_string(),
        "Onefc".to_string(),
        "Threedos".to_string(),
        "AwsTenant-region:eu-west-3-tenant_id:eu-west-3_gGVCx53Es".to_string(), // Trace, external partner
        "Arden".to_string(),
        "FanTV".to_string(),
        "EveFrontier".to_string(),
        "TestEveFrontier".to_string(),
        "PtuEveFrontier".to_string(),
        "AwsTenant-region:ap-southeast-1-tenant_id:ap-southeast-1_2QQPyQXDz".to_string(), // Decot, external partner
        "AwsTenant-region:eu-north-1-tenant_id:eu-north-1_Bpct2JyBg".to_string(), // test Gamma Prime, external partner
        "AwsTenant-region:eu-north-1-tenant_id:eu-north-1_4HdQTpt3E".to_string(), // Gamma Prime, external partner
    ]);
    map.insert(Chain::Mainnet, providers.clone());
    map.insert(Chain::Testnet, providers);
    map.insert(Chain::Unknown, experimental_providers);
    map
}

fn default_authority_store_pruning_config() -> AuthorityStorePruningConfig {
    AuthorityStorePruningConfig::default()
}

fn default_grpc_address() -> Multiaddr {
    "/ip4/0.0.0.0/tcp/8080".parse().unwrap()
}
fn default_authority_key_pair() -> AuthorityKeyPairWithPath {
    AuthorityKeyPairWithPath::new(get_key_pair_from_rng::<AuthorityKeyPair, _>(&mut OsRng).1)
}

fn default_worker_key_pair() -> WorkerKeyPairWithPath {
    WorkerKeyPairWithPath::new(WorkerKeyPair::Ed25519(
        get_key_pair_from_rng::<NetworkKeyPair, _>(&mut OsRng).1,
    ))
}

fn default_key_pair() -> KeyPairWithPath {
    KeyPairWithPath::new(
        get_key_pair_from_rng::<AccountKeyPair, _>(&mut OsRng)
            .1
            .into(),
    )
}

fn default_metrics_address() -> SocketAddr {
    use std::net::{IpAddr, Ipv4Addr};
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), 9184)
}

pub fn default_admin_interface_port() -> u16 {
    1337
}

pub fn default_fullnode_http_address() -> SocketAddr {
    use std::net::{IpAddr, Ipv4Addr};
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), 9000)
}

pub fn default_concurrency_limit() -> Option<usize> {
    Some(DEFAULT_GRPC_CONCURRENCY_LIMIT)
}

pub fn default_end_of_epoch_broadcast_channel_capacity() -> usize {
    128
}

pub fn bool_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

impl Config for NodeConfig {}

impl NodeConfig {
    /// Same as `Config::load`, but not generic, so the deserializer is compiled in this crate
    /// instead of in each binary that loads a node config.
    pub fn load_from_path(path: &Path) -> Result<Self, anyhow::Error> {
        <Self as Config>::load(path)
    }

    pub fn protocol_key_pair(&self) -> &AuthorityKeyPair {
        self.protocol_key_pair.authority_keypair()
    }

    /// Window during which a given transaction is allowed into consensus at most once, used to
    /// suppress duplicate resubmissions at the submission handler.
    pub fn recent_submission_dedup_window(&self) -> Duration {
        Duration::from_millis(self.recent_submission_dedup_window_ms.unwrap_or(1000))
    }

    /// The Ed25519 key of the worker key pair.
    pub fn worker_key_pair(&self) -> &NetworkKeyPair {
        self.worker_key_pair.keypair().ed25519()
    }

    /// The key pair that signs this node's consensus blocks.
    pub fn consensus_protocol_key_pair(&self) -> consensus_config::ProtocolKeyPair {
        let keypair = self.worker_key_pair.keypair();
        consensus_config::ProtocolKeyPair::new(keypair.ed25519().copy()).with_pq_key(
            keypair
                .fndsa512()
                .map(|key| consensus_config::PqProtocolKeyPair::new(key.copy())),
        )
    }

    pub fn network_key_pair(&self) -> &NetworkKeyPair {
        match self.network_key_pair.keypair() {
            SuiKeyPair::Ed25519(kp) => kp,
            other => panic!(
                "Invalid keypair type: {:?}, only Ed25519 is allowed for network key",
                other
            ),
        }
    }

    pub fn pq_network_key(&self) -> Option<consensus_config::PqNetworkKey> {
        self.pq_network_key
            .as_ref()
            .map(PqNetworkKeyWithPath::network_key)
    }

    pub fn next_pq_network_key(&self) -> Option<consensus_config::PqNetworkKey> {
        self.next_pq_network_key
            .as_ref()
            .map(PqNetworkKeyWithPath::network_key)
    }

    /// `pq-network-key` and `next-pq-network-key`, the keys this node can show.
    pub fn pq_network_keys(&self) -> Vec<consensus_config::PqNetworkKey> {
        [&self.pq_network_key, &self.next_pq_network_key]
            .into_iter()
            .flatten()
            .map(PqNetworkKeyWithPath::network_key)
            .collect()
    }

    pub fn protocol_public_key(&self) -> AuthorityPublicKeyBytes {
        self.protocol_key_pair().public().into()
    }

    pub fn db_path(&self) -> PathBuf {
        self.db_path.join("live")
    }

    pub fn db_checkpoint_path(&self) -> PathBuf {
        self.db_path.join("db_checkpoints")
    }

    pub fn db_store_path(&self) -> PathBuf {
        self.db_path().join("store")
    }

    pub fn archive_path(&self) -> PathBuf {
        self.db_path.join("archive")
    }

    pub fn snapshot_path(&self) -> PathBuf {
        self.db_path.join("snapshot")
    }

    pub fn network_address(&self) -> &Multiaddr {
        &self.network_address
    }

    pub fn consensus_config(&self) -> Option<&ConsensusConfig> {
        self.consensus_config.as_ref()
    }

    /// The address a fullnode serves plaintext RPC on: `rpc.http-address`,
    /// then the deprecated `json-rpc-address`, then `0.0.0.0:9000`. Validators
    /// serve plaintext only on `rpc.http-address`.
    pub fn fullnode_http_address(&self) -> SocketAddr {
        self.rpc
            .as_ref()
            .and_then(|rpc| rpc.http_address)
            .or(self.json_rpc_address)
            .unwrap_or_else(default_fullnode_http_address)
    }

    /// Returns the node role as declared by configuration. This is the
    /// *intended* role used for one-time startup decisions (e.g. whether to
    /// create RPC servers or index stores). The authoritative per-epoch role
    /// lives on `AuthorityPerEpochStore::node_role()`.
    pub fn intended_node_role(&self) -> NodeRole {
        let has_consensus_config = self.consensus_config.is_some();

        match (self.fullnode_sync_mode, has_consensus_config) {
            (Some(FullNodeSyncMode::ConsensusObserver), _) => {
                assert!(
                    self.has_observer_config_peers(),
                    "Observer peers must be configured when sync mode is ConsensusObserver"
                );
                NodeRole::FullNode(FullNodeSyncMode::ConsensusObserver)
            }
            (Some(FullNodeSyncMode::StateSyncOnly), true) => {
                panic!("Consensus config should not be set for a StateSyncOnly full node");
            }
            (Some(FullNodeSyncMode::StateSyncOnly), false) => {
                NodeRole::FullNode(FullNodeSyncMode::StateSyncOnly)
            }
            (None, false) => NodeRole::FullNode(FullNodeSyncMode::StateSyncOnly),
            (None, true) => NodeRole::Validator,
        }
    }

    pub fn has_observer_config_peers(&self) -> bool {
        self.consensus_config
            .as_ref()
            .and_then(|c| c.parameters.as_ref())
            .map(|p| !p.observer.peers.is_empty())
            .unwrap_or(false)
    }

    pub fn genesis(&self) -> Result<&genesis::Genesis> {
        self.genesis.genesis()
    }

    pub fn sui_address(&self) -> SuiAddress {
        (&self.account_key_pair.keypair().public()).into()
    }

    pub fn archive_reader_config(&self) -> Option<ArchiveReaderConfig> {
        self.state_archive_read_config
            .first()
            .map(|config| ArchiveReaderConfig {
                ingestion_url: config.ingestion_url.clone(),
                remote_store_options: config.remote_store_options.clone(),
                remote_store_headers: config.remote_store_headers.clone(),
                download_concurrency: NonZeroUsize::new(config.concurrency)
                    .unwrap_or(NonZeroUsize::new(5).unwrap()),
                remote_store_config: ObjectStoreConfig::default(),
            })
    }

    pub fn rpc(&self) -> Option<&crate::RpcConfig> {
        self.rpc.as_ref()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub enum ConsensusProtocol {
    #[serde(rename = "narwhal")]
    Narwhal,
    #[serde(rename = "mysticeti")]
    Mysticeti,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct ConsensusConfig {
    // Base consensus DB path for all epochs.
    pub db_path: PathBuf,

    // The number of epochs for which to retain the consensus DBs. Setting it to 0 will make a consensus DB getting
    // dropped as soon as system is switched to a new epoch.
    pub db_retention_epochs: Option<u64>,

    // Pruner will run on every epoch change but it will also check periodically on every `db_pruner_period_secs`
    // seconds to see if there are any epoch DBs to remove.
    pub db_pruner_period_secs: Option<u64>,

    /// Maximum number of pending transactions to submit to consensus, including those
    /// in submission wait.
    /// Default to 20_000 inflight limit, assuming 20_000 txn tps * 1 sec consensus latency.
    pub max_pending_transactions: Option<usize>,

    pub parameters: Option<ConsensusParameters>,

    /// Override for the consensus network listen address.
    /// When set, Mysticeti binds to this address instead of deriving from the committee.
    /// Address override is advertised via the discovery protocol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen_address: Option<Multiaddr>,

    /// External consensus address that should be advertised via the discovery protocol,
    /// if it is different from `listen_address` above.
    ///
    /// When neither this nor `listen_address` is set, peers use the on-chain committee address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_address: Option<Multiaddr>,
}

impl ConsensusConfig {
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn max_pending_transactions(&self) -> usize {
        self.max_pending_transactions.unwrap_or(20_000)
    }

    pub fn db_retention_epochs(&self) -> u64 {
        self.db_retention_epochs.unwrap_or(0)
    }

    pub fn db_pruner_period(&self) -> Duration {
        // Default to 1 hour
        self.db_pruner_period_secs
            .map(Duration::from_secs)
            .unwrap_or(Duration::from_secs(3_600))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct CheckpointExecutorConfig {
    /// Upper bound on the number of checkpoints that can be concurrently executed
    ///
    /// If unspecified, this will default to `200`
    #[serde(default = "default_checkpoint_execution_max_concurrency")]
    pub checkpoint_execution_max_concurrency: usize,

    /// Number of seconds to wait for effects of a batch of transactions
    /// before logging a warning. Note that we will continue to retry
    /// indefinitely
    ///
    /// If unspecified, this will default to `10`.
    #[serde(default = "default_local_execution_timeout_sec")]
    pub local_execution_timeout_sec: u64,

    /// Optional directory used for data ingestion pipeline
    /// When specified, each executed checkpoint will be saved in a local directory for post processing
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_ingestion_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct ExpensiveSafetyCheckConfig {
    /// If enabled, at epoch boundary, we will check that the storage
    /// fund balance is always identical to the sum of the storage
    /// rebate of all live objects, and that the total SUI in the network remains
    /// the same.
    #[serde(default)]
    enable_epoch_sui_conservation_check: bool,

    /// If enabled, we will check that the total SUI in all input objects of a tx
    /// (both the Move part and the storage rebate) matches the total SUI in all
    /// output objects of the tx + gas fees
    #[serde(default)]
    enable_deep_per_tx_sui_conservation_check: bool,

    /// Disable epoch SUI conservation check even when we are running in debug mode.
    #[serde(default)]
    force_disable_epoch_sui_conservation_check: bool,

    /// If enabled, at epoch boundary, we will check that the accumulated
    /// live object state matches the end of epoch root state digest.
    #[serde(default)]
    enable_state_consistency_check: bool,

    /// Disable state consistency check even when we are running in debug mode.
    #[serde(default)]
    force_disable_state_consistency_check: bool,
    // TODO: Add more expensive checks here
}

impl ExpensiveSafetyCheckConfig {
    pub fn new_enable_all() -> Self {
        Self {
            enable_epoch_sui_conservation_check: true,
            enable_deep_per_tx_sui_conservation_check: true,
            force_disable_epoch_sui_conservation_check: false,
            enable_state_consistency_check: true,
            force_disable_state_consistency_check: false,
        }
    }

    pub fn new_disable_all() -> Self {
        Self {
            enable_epoch_sui_conservation_check: false,
            enable_deep_per_tx_sui_conservation_check: false,
            force_disable_epoch_sui_conservation_check: true,
            enable_state_consistency_check: false,
            force_disable_state_consistency_check: true,
        }
    }

    pub fn force_disable_epoch_sui_conservation_check(&mut self) {
        self.force_disable_epoch_sui_conservation_check = true;
    }

    pub fn enable_epoch_sui_conservation_check(&self) -> bool {
        (self.enable_epoch_sui_conservation_check || cfg!(debug_assertions))
            && !self.force_disable_epoch_sui_conservation_check
    }

    pub fn force_disable_state_consistency_check(&mut self) {
        self.force_disable_state_consistency_check = true;
    }

    pub fn enable_state_consistency_check(&self) -> bool {
        (self.enable_state_consistency_check || cfg!(debug_assertions))
            && !self.force_disable_state_consistency_check
    }

    pub fn enable_deep_per_tx_sui_conservation_check(&self) -> bool {
        self.enable_deep_per_tx_sui_conservation_check || cfg!(debug_assertions)
    }
}

fn default_checkpoint_execution_max_concurrency() -> usize {
    4
}

fn default_local_execution_timeout_sec() -> u64 {
    30
}

impl Default for CheckpointExecutorConfig {
    fn default() -> Self {
        Self {
            checkpoint_execution_max_concurrency: default_checkpoint_execution_max_concurrency(),
            local_execution_timeout_sec: default_local_execution_timeout_sec(),
            data_ingestion_dir: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct AuthorityStorePruningConfig {
    /// number of the latest epoch dbs to retain
    #[serde(default = "default_num_latest_epoch_dbs_to_retain")]
    pub num_latest_epoch_dbs_to_retain: usize,
    /// time interval used by the pruner to determine whether there are any epoch DBs to remove
    #[serde(default = "default_epoch_db_pruning_period_secs")]
    pub epoch_db_pruning_period_secs: u64,
    /// number of epochs to keep the latest version of objects for.
    /// Note that a zero value corresponds to an aggressive pruner.
    /// This mode is experimental and needs to be used with caution.
    /// Use `u64::MAX` to disable the pruner for the objects.
    #[serde(default)]
    pub num_epochs_to_retain: u64,
    /// pruner's runtime interval used for aggressive mode
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pruning_run_delay_seconds: Option<u64>,
    /// maximum number of checkpoints in the pruning batch. Can be adjusted to increase performance
    #[serde(default = "default_max_checkpoints_in_batch")]
    pub max_checkpoints_in_batch: usize,
    /// maximum number of transaction in the pruning batch
    #[serde(default = "default_max_transactions_in_batch")]
    pub max_transactions_in_batch: usize,
    /// enables periodic background compaction for old SST files whose last modified time is
    /// older than `periodic_compaction_threshold_days` days.
    /// That ensures that all sst files eventually go through the compaction process
    #[serde(
        default = "default_periodic_compaction_threshold_days",
        skip_serializing_if = "Option::is_none"
    )]
    pub periodic_compaction_threshold_days: Option<usize>,
    /// Optional periodic-compaction interval override for the embedded
    /// RPC store's transaction and event bitmap SSTs, in days. When
    /// omitted, the RPC store's RocksDB configuration uses its 7-day
    /// default. Zero disables periodic compaction; positive values are
    /// the SST-age interval.
    ///
    /// Expired merge-written buckets may need one interval to
    /// materialize and another to be filtered, so this is not a
    /// wall-clock deletion SLA.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_store_bitmap_periodic_compaction_days: Option<u64>,
    /// Number of per-checkpoint RocksDB snapshots the embedded RPC store
    /// retains in memory. The store's synchronizer takes a snapshot each
    /// time every pipeline in its cohort has committed a checkpoint; once
    /// this many are retained, each new one evicts the oldest. Zero
    /// disables snapshotting.
    ///
    /// These snapshots back consistent pagination and checkpoint-pinned
    /// reads on `StateService`. Retaining them prevents compaction from
    /// dropping keys overwritten or deleted after the oldest retained
    /// snapshot, and from combining merge operands that a snapshot
    /// separates, so a key merged in many checkpoints (a balance, the
    /// current bitmap bucket) keeps up to one operand per checkpoint in
    /// the window for reads to fold. Larger values therefore cost disk
    /// space, compaction work, and read latency. At ~4 checkpoints per
    /// second, the default of 15,000 snapshots spans about an hour.
    #[serde(
        default = "default_rpc_store_num_checkpoint_snapshots_to_retain",
        skip_serializing_if = "is_default_rpc_store_num_checkpoint_snapshots_to_retain"
    )]
    pub rpc_store_num_checkpoint_snapshots_to_retain: usize,
    /// number of epochs to keep the latest version of transactions and effects for
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_epochs_to_retain_for_checkpoints: Option<u64>,
    /// disables object tombstone pruning. We don't serialize it if it is the default value, false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub killswitch_tombstone_pruning: bool,
    #[serde(default = "default_smoothing", skip_serializing_if = "is_true")]
    pub smooth: bool,
}

fn default_num_latest_epoch_dbs_to_retain() -> usize {
    3
}

fn default_epoch_db_pruning_period_secs() -> u64 {
    3600
}

fn default_max_transactions_in_batch() -> usize {
    1000
}

fn default_max_checkpoints_in_batch() -> usize {
    10
}

fn default_smoothing() -> bool {
    cfg!(not(test))
}

fn default_periodic_compaction_threshold_days() -> Option<usize> {
    Some(1)
}

const DEFAULT_RPC_STORE_NUM_CHECKPOINT_SNAPSHOTS_TO_RETAIN: usize = 15_000;

fn default_rpc_store_num_checkpoint_snapshots_to_retain() -> usize {
    DEFAULT_RPC_STORE_NUM_CHECKPOINT_SNAPSHOTS_TO_RETAIN
}

fn is_default_rpc_store_num_checkpoint_snapshots_to_retain(value: &usize) -> bool {
    *value == DEFAULT_RPC_STORE_NUM_CHECKPOINT_SNAPSHOTS_TO_RETAIN
}

impl Default for AuthorityStorePruningConfig {
    fn default() -> Self {
        Self {
            num_latest_epoch_dbs_to_retain: default_num_latest_epoch_dbs_to_retain(),
            epoch_db_pruning_period_secs: default_epoch_db_pruning_period_secs(),
            num_epochs_to_retain: 0,
            pruning_run_delay_seconds: if cfg!(msim) { Some(2) } else { None },
            max_checkpoints_in_batch: default_max_checkpoints_in_batch(),
            max_transactions_in_batch: default_max_transactions_in_batch(),
            periodic_compaction_threshold_days: None,
            rpc_store_bitmap_periodic_compaction_days: None,
            rpc_store_num_checkpoint_snapshots_to_retain:
                default_rpc_store_num_checkpoint_snapshots_to_retain(),
            num_epochs_to_retain_for_checkpoints: if cfg!(msim) { Some(2) } else { None },
            killswitch_tombstone_pruning: false,
            smooth: true,
        }
    }
}

impl AuthorityStorePruningConfig {
    pub fn set_num_epochs_to_retain(&mut self, num_epochs_to_retain: u64) {
        self.num_epochs_to_retain = num_epochs_to_retain;
    }

    pub fn set_num_epochs_to_retain_for_checkpoints(&mut self, num_epochs_to_retain: Option<u64>) {
        self.num_epochs_to_retain_for_checkpoints = num_epochs_to_retain;
    }

    pub fn num_epochs_to_retain_for_checkpoints(&self) -> Option<u64> {
        self.num_epochs_to_retain_for_checkpoints
            // if n less than 2, coerce to 2 and log
            .map(|n| {
                if n < 2 {
                    info!("num_epochs_to_retain_for_checkpoints must be at least 2, rounding up from {}", n);
                    2
                } else {
                    n
                }
            })
    }

    pub fn set_killswitch_tombstone_pruning(&mut self, killswitch_tombstone_pruning: bool) {
        self.killswitch_tombstone_pruning = killswitch_tombstone_pruning;
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct MetricsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_interval_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_url: Option<String>,
}

#[derive(Default, Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct DBCheckpointConfig {
    #[serde(default)]
    pub perform_db_checkpoints_at_epoch_end: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_store_config: Option<ObjectStoreConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prune_and_compact_before_upload: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ArchiveReaderConfig {
    pub remote_store_config: ObjectStoreConfig,
    pub download_concurrency: NonZeroUsize,
    pub ingestion_url: Option<String>,
    pub remote_store_options: Vec<(String, String)>,
    pub remote_store_headers: Vec<(String, String)>,
}

#[derive(Default, Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct StateArchiveConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_store_config: Option<ObjectStoreConfig>,
    pub concurrency: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ingestion_url: Option<String>,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        default,
        deserialize_with = "deserialize_remote_store_options"
    )]
    pub remote_store_options: Vec<(String, String)>,
    /// Default headers (name, value) attached to every archive store request,
    /// e.g. `x-goog-user-project` to bill a GCS requester-pays bucket. Unlike
    /// `remote_store_options`, these are HTTP headers, not object-store config keys.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub remote_store_headers: Vec<(String, String)>,
}

#[derive(Default, Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct StateSnapshotConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_store_config: Option<ObjectStoreConfig>,
    pub concurrency: usize,
    /// Archive snapshots every N epochs. If set to 0, archival is disabled.
    /// Archived snapshots are copied to `archive/epoch_<N>/` in the same bucket
    /// and are intended to be kept indefinitely.
    #[serde(default)]
    pub archive_interval_epochs: u64,
}

/// Configuration for the threshold(s) at which we consider the system
/// to be overloaded. When one of the threshold is passed, the node may
/// stop processing new transactions and/or certificates until the congestion
/// resolves.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct AuthorityOverloadConfig {
    #[serde(default = "default_max_txn_age_in_queue")]
    pub max_txn_age_in_queue: Duration,

    // The interval of checking overload signal.
    #[serde(default = "default_overload_monitor_interval")]
    pub overload_monitor_interval: Duration,

    // The execution queueing latency when entering load shedding mode.
    #[serde(default = "default_execution_queue_latency_soft_limit")]
    pub execution_queue_latency_soft_limit: Duration,

    // The execution queueing latency when entering aggressive load shedding mode.
    #[serde(default = "default_execution_queue_latency_hard_limit")]
    pub execution_queue_latency_hard_limit: Duration,

    // The maximum percentage of transactions to shed in load shedding mode.
    #[serde(default = "default_max_load_shedding_percentage")]
    pub max_load_shedding_percentage: u32,

    // When in aggressive load shedding mode, the minimum percentage of
    // transactions to shed.
    #[serde(default = "default_min_load_shedding_percentage_above_hard_limit")]
    pub min_load_shedding_percentage_above_hard_limit: u32,

    // If transaction ready rate is below this rate, we consider the validator
    // is well under used, and will not enter load shedding mode.
    #[serde(default = "default_safe_transaction_ready_rate")]
    pub safe_transaction_ready_rate: u32,

    // When set to true, transaction signing may be rejected when the validator
    // is overloaded.
    #[serde(default = "default_check_system_overload_at_signing")]
    pub check_system_overload_at_signing: bool,

    // Reject a transaction if transaction manager queue length is above this threshold.
    // 100_000 = 10k TPS * 5s resident time in transaction manager (pending + executing) * 2.
    #[serde(default = "default_max_transaction_manager_queue_length")]
    pub max_transaction_manager_queue_length: usize,

    // Reject a transaction if the number of pending transactions depending on the object
    // is above the threshold.
    #[serde(default = "default_max_transaction_manager_per_object_queue_length")]
    pub max_transaction_manager_per_object_queue_length: usize,

    // Fraction of max_pending_transactions that determines the admission queue
    // capacity. During congestion, the queue evicts the lowest gas price entries
    // to make room for higher ones. Capacity = max_pending_transactions * fraction.
    #[serde(default = "default_admission_queue_capacity_fraction")]
    pub admission_queue_capacity_fraction: f64,

    // Enables use of a gas-price-based priority queue for load shedding of
    // transactions at admission time. If false, when consensus is saturated, transactions
    // are rejected with TooManyTransactionsPendingConsensus. Ignored unless
    // `consensus_transaction_pool.enabled` is set false.
    #[serde(default = "default_admission_queue_enabled")]
    pub admission_queue_enabled: bool,

    // Failover timeout for the admission queue. If the queue has not made forward
    // progress (draining an entry or observing an empty queue) within this window,
    // it is presumed stuck and new transactions bypass it (using the same saturation
    // reject behavior as when the queue is disabled) until progress resumes.
    #[serde(default = "default_admission_queue_failover_timeout")]
    pub admission_queue_failover_timeout: Duration,
}

fn default_max_txn_age_in_queue() -> Duration {
    Duration::from_millis(1000)
}

fn default_overload_monitor_interval() -> Duration {
    Duration::from_secs(10)
}

fn default_execution_queue_latency_soft_limit() -> Duration {
    Duration::from_secs(1)
}

fn default_execution_queue_latency_hard_limit() -> Duration {
    Duration::from_secs(10)
}

fn default_max_load_shedding_percentage() -> u32 {
    95
}

fn default_min_load_shedding_percentage_above_hard_limit() -> u32 {
    50
}

fn default_safe_transaction_ready_rate() -> u32 {
    100
}

fn default_check_system_overload_at_signing() -> bool {
    true
}

fn default_max_transaction_manager_queue_length() -> usize {
    100_000
}

fn default_max_transaction_manager_per_object_queue_length() -> usize {
    2000
}

fn default_admission_queue_capacity_fraction() -> f64 {
    0.5
}

fn default_admission_queue_enabled() -> bool {
    true
}

fn default_admission_queue_failover_timeout() -> Duration {
    Duration::from_secs(30)
}

impl Default for AuthorityOverloadConfig {
    fn default() -> Self {
        Self {
            max_txn_age_in_queue: default_max_txn_age_in_queue(),
            overload_monitor_interval: default_overload_monitor_interval(),
            execution_queue_latency_soft_limit: default_execution_queue_latency_soft_limit(),
            execution_queue_latency_hard_limit: default_execution_queue_latency_hard_limit(),
            max_load_shedding_percentage: default_max_load_shedding_percentage(),
            min_load_shedding_percentage_above_hard_limit:
                default_min_load_shedding_percentage_above_hard_limit(),
            safe_transaction_ready_rate: default_safe_transaction_ready_rate(),
            check_system_overload_at_signing: true,
            max_transaction_manager_queue_length: default_max_transaction_manager_queue_length(),
            max_transaction_manager_per_object_queue_length:
                default_max_transaction_manager_per_object_queue_length(),
            admission_queue_capacity_fraction: default_admission_queue_capacity_fraction(),
            admission_queue_enabled: default_admission_queue_enabled(),
            admission_queue_failover_timeout: default_admission_queue_failover_timeout(),
        }
    }
}

fn default_authority_overload_config() -> AuthorityOverloadConfig {
    AuthorityOverloadConfig::default()
}

fn default_traffic_controller_policy_config() -> Option<PolicyConfig> {
    Some(PolicyConfig::default_dos_protection_policy())
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Eq)]
pub struct Genesis {
    #[serde(flatten)]
    location: GenesisLocation,

    #[serde(skip)]
    genesis: once_cell::sync::OnceCell<genesis::Genesis>,
}

impl Genesis {
    pub fn new(genesis: genesis::Genesis) -> Self {
        Self {
            location: GenesisLocation::InPlace { genesis },
            genesis: Default::default(),
        }
    }

    pub fn new_from_file<P: Into<PathBuf>>(path: P) -> Self {
        Self {
            location: GenesisLocation::File {
                genesis_file_location: path.into(),
            },
            genesis: Default::default(),
        }
    }

    pub fn genesis(&self) -> Result<&genesis::Genesis> {
        match &self.location {
            GenesisLocation::InPlace { genesis } => Ok(genesis),
            GenesisLocation::File {
                genesis_file_location,
            } => self
                .genesis
                .get_or_try_init(|| genesis::Genesis::load(genesis_file_location)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Eq)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)]
enum GenesisLocation {
    InPlace {
        genesis: genesis::Genesis,
    },
    File {
        #[serde(rename = "genesis-file-location")]
        genesis_file_location: PathBuf,
    },
}

/// Wrapper struct for SuiKeyPair that can be deserialized from a file path. Used by network and account keypair.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct KeyPairWithPath {
    #[serde(flatten)]
    location: KeyPairLocation,

    #[serde(skip)]
    keypair: OnceCell<Arc<SuiKeyPair>>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Eq)]
#[serde_as]
#[serde(untagged)]
enum KeyPairLocation {
    InPlace {
        #[serde_as(as = "Arc<KeyPairBase64>")]
        value: Arc<SuiKeyPair>,
    },
    File {
        #[serde(rename = "path")]
        path: PathBuf,
    },
}

impl KeyPairWithPath {
    pub fn new(kp: SuiKeyPair) -> Self {
        let cell: OnceCell<Arc<SuiKeyPair>> = OnceCell::new();
        let arc_kp = Arc::new(kp);
        // OK to unwrap panic because authority should not start without all keypairs loaded.
        cell.set(arc_kp.clone()).expect("Failed to set keypair");
        Self {
            location: KeyPairLocation::InPlace { value: arc_kp },
            keypair: cell,
        }
    }

    pub fn new_from_path(path: PathBuf) -> Self {
        let cell: OnceCell<Arc<SuiKeyPair>> = OnceCell::new();
        // OK to unwrap panic because authority should not start without all keypairs loaded.
        cell.set(Arc::new(read_keypair_from_file(&path).unwrap_or_else(
            |e| panic!("Invalid keypair file at path {:?}: {e}", path),
        )))
        .expect("Failed to set keypair");
        Self {
            location: KeyPairLocation::File { path },
            keypair: cell,
        }
    }

    pub fn keypair(&self) -> &SuiKeyPair {
        self.keypair
            .get_or_init(|| match &self.location {
                KeyPairLocation::InPlace { value } => value.clone(),
                KeyPairLocation::File { path } => {
                    // OK to unwrap panic because authority should not start without all keypairs loaded.
                    Arc::new(
                        read_keypair_from_file(path).unwrap_or_else(|e| {
                            panic!("Invalid keypair file at path {:?}: {e}", path)
                        }),
                    )
                }
            })
            .as_ref()
    }
}

/// The worker key of a node. It is an Ed25519 key in the encoding of `SuiKeyPair`, or an
/// Ed25519 + FN-DSA-512 key in the encoding of `Ed25519FnDsa512KeyPair`, either in place
/// (`value`) or in a file (`path`).
#[derive(Clone, Deserialize, Serialize)]
pub struct WorkerKeyPairWithPath {
    #[serde(flatten)]
    location: WorkerKeyPairLocation,

    #[serde(skip)]
    keypair: OnceCell<Arc<WorkerKeyPair>>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
enum WorkerKeyPairLocation {
    InPlace { value: InPlaceWorkerKeyPair },
    File { path: PathBuf },
}

/// The encoded worker key pair, in place in the config. It is decoded when the node first
/// uses it, since a full node does not use its worker key. The text is zeroed when it is dropped.
#[derive(Clone)]
struct InPlaceWorkerKeyPair(Zeroizing<String>);

impl Serialize for InPlaceWorkerKeyPair {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for InPlaceWorkerKeyPair {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|value| Self(Zeroizing::new(value)))
    }
}

// A node holds one worker key, so the size of the variants does not matter.
#[allow(clippy::large_enum_variant)]
pub enum WorkerKeyPair {
    Ed25519(NetworkKeyPair),
    Ed25519FnDsa512(Ed25519FnDsa512KeyPair),
}

impl WorkerKeyPair {
    pub fn ed25519(&self) -> &NetworkKeyPair {
        match self {
            Self::Ed25519(keypair) => keypair,
            Self::Ed25519FnDsa512(keypair) => keypair.ed25519(),
        }
    }

    pub fn fndsa512(&self) -> Option<&FNDSA512KeyPair> {
        match self {
            Self::Ed25519(_) => None,
            Self::Ed25519FnDsa512(keypair) => Some(keypair.fndsa512()),
        }
    }

    pub fn encode_base64(&self) -> String {
        match self {
            Self::Ed25519(keypair) => SuiKeyPair::Ed25519(keypair.copy()).encode_base64(),
            Self::Ed25519FnDsa512(keypair) => keypair.encode_base64(),
        }
    }

    /// Reads a worker key file, which holds an Ed25519 key in the encoding of `SuiKeyPair` or
    /// an Ed25519 + FN-DSA-512 key.
    pub fn read_from_file(path: &Path) -> Result<Self> {
        Self::decode_base64(&Zeroizing::new(std::fs::read_to_string(path)?))
    }

    pub fn into_ed25519(self) -> NetworkKeyPair {
        match self {
            Self::Ed25519(keypair) => keypair,
            Self::Ed25519FnDsa512(keypair) => keypair.ed25519().copy(),
        }
    }

    pub fn decode_base64(value: &str) -> Result<Self> {
        let value = value.trim();
        if let Ok(keypair) = Ed25519FnDsa512KeyPair::decode_base64(value) {
            return Ok(Self::Ed25519FnDsa512(keypair));
        }
        match SuiKeyPair::decode_base64(value).map_err(|e| anyhow::anyhow!(e))? {
            SuiKeyPair::Ed25519(keypair) => Ok(Self::Ed25519(keypair)),
            other => Err(anyhow::anyhow!(
                "a worker key must be Ed25519 or Ed25519 + FN-DSA-512, not {}",
                other.public().scheme()
            )),
        }
    }
}

impl WorkerKeyPairWithPath {
    pub fn new(keypair: WorkerKeyPair) -> Self {
        Self {
            location: WorkerKeyPairLocation::InPlace {
                value: InPlaceWorkerKeyPair(Zeroizing::new(keypair.encode_base64())),
            },
            keypair: OnceCell::with_value(Arc::new(keypair)),
        }
    }

    pub fn new_from_path(path: PathBuf) -> Self {
        let keypair = Self {
            location: WorkerKeyPairLocation::File { path },
            keypair: OnceCell::new(),
        };
        keypair.keypair();
        keypair
    }

    pub fn keypair(&self) -> &WorkerKeyPair {
        // OK to panic because the node should not start without its keys. The messages leave
        // out the key.
        self.keypair.get_or_init(|| match &self.location {
            WorkerKeyPairLocation::InPlace { value } => Arc::new(
                WorkerKeyPair::decode_base64(&value.0)
                    .unwrap_or_else(|e| panic!("Invalid worker key pair: {e}")),
            ),
            WorkerKeyPairLocation::File { path } => {
                Arc::new(WorkerKeyPair::read_from_file(path).unwrap_or_else(|e| {
                    panic!("Invalid worker key pair file at path {:?}: {e}", path)
                }))
            }
        })
    }
}

// By hand so the key never gets printed: the admin endpoint returns the node config's Debug.
impl std::fmt::Debug for WorkerKeyPairWithPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.location {
            WorkerKeyPairLocation::InPlace { .. } => f.write_str("WorkerKeyPairWithPath(..)"),
            WorkerKeyPairLocation::File { path } => {
                write!(f, "WorkerKeyPairWithPath(path: {path:?})")
            }
        }
    }
}

/// Wrapper struct for AuthorityKeyPair that can be deserialized from a file path.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct AuthorityKeyPairWithPath {
    #[serde(flatten)]
    location: AuthorityKeyPairLocation,

    #[serde(skip)]
    keypair: OnceCell<Arc<AuthorityKeyPair>>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Eq)]
#[serde_as]
#[serde(untagged)]
enum AuthorityKeyPairLocation {
    InPlace { value: Arc<AuthorityKeyPair> },
    File { path: PathBuf },
}

impl AuthorityKeyPairWithPath {
    pub fn new(kp: AuthorityKeyPair) -> Self {
        let cell: OnceCell<Arc<AuthorityKeyPair>> = OnceCell::new();
        let arc_kp = Arc::new(kp);
        // OK to unwrap panic because authority should not start without all keypairs loaded.
        cell.set(arc_kp.clone())
            .expect("Failed to set authority keypair");
        Self {
            location: AuthorityKeyPairLocation::InPlace { value: arc_kp },
            keypair: cell,
        }
    }

    pub fn new_from_path(path: PathBuf) -> Self {
        let cell: OnceCell<Arc<AuthorityKeyPair>> = OnceCell::new();
        // OK to unwrap panic because authority should not start without all keypairs loaded.
        cell.set(Arc::new(
            read_authority_keypair_from_file(&path)
                .unwrap_or_else(|_| panic!("Invalid authority keypair file at path {:?}", path)),
        ))
        .expect("Failed to set authority keypair");
        Self {
            location: AuthorityKeyPairLocation::File { path },
            keypair: cell,
        }
    }

    pub fn authority_keypair(&self) -> &AuthorityKeyPair {
        self.keypair
            .get_or_init(|| match &self.location {
                AuthorityKeyPairLocation::InPlace { value } => value.clone(),
                AuthorityKeyPairLocation::File { path } => {
                    // OK to unwrap panic because authority should not start without all keypairs loaded.
                    Arc::new(
                        read_authority_keypair_from_file(path).unwrap_or_else(|_| {
                            panic!("Invalid authority keypair file {:?}", path)
                        }),
                    )
                }
            })
            .as_ref()
    }
}

/// The variant names the scheme.
// ML-DSA-44 is the one scheme for now. Another one is a new variant here, in
// `consensus_config::PqNetworkKey` and in `sui_tls::AuthPrivateKey`, and an option in the
// `sui validator` commands that make and register the key. The scheme must also be one that
// `sui_types::sui_system_state::validator_pq_pubkey::ValidatorPqPublicKey` accepts.
#[derive(Clone, Deserialize, Serialize)]
pub enum PqNetworkKeyWithPath {
    /// An ML-DSA-44 (FIPS 204) seed, in place or in a file.
    #[serde(rename = "ml-dsa-44")]
    MlDsa44(SeedWithPath),
}

impl PqNetworkKeyWithPath {
    fn network_key(&self) -> consensus_config::PqNetworkKey {
        match self {
            Self::MlDsa44(seed) => consensus_config::PqNetworkKey::MlDsa44(seed.seed()),
        }
    }
}

// By hand so the seed never gets printed: the admin endpoint returns the node config's Debug.
impl std::fmt::Debug for PqNetworkKeyWithPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MlDsa44(_) => f.write_str("MlDsa44(..)"),
        }
    }
}

/// Base64 of `VALIDATOR_MLDSA44_FLAG || 32-byte seed`, either in place (`value`) or in a file
/// (`path`). Protocol and bridge authority key files hold 32 bytes without a flag, so the flag
/// keeps one kind of file from being read as the other.
#[derive(Clone, Deserialize, Serialize)]
pub struct SeedWithPath {
    #[serde(flatten)]
    location: SeedLocation,

    #[serde(skip)]
    seed: OnceCell<[u8; 32]>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
enum SeedLocation {
    InPlace { value: String },
    File { path: PathBuf },
}

impl SeedWithPath {
    pub fn new(seed: [u8; 32]) -> Self {
        Self {
            location: SeedLocation::InPlace {
                value: Self::encode(&seed).to_string(),
            },
            seed: OnceCell::with_value(seed),
        }
    }

    /// What a file that holds `seed` contains.
    pub fn encode(seed: &[u8; 32]) -> Zeroizing<String> {
        let bytes = Zeroizing::new([&[VALIDATOR_MLDSA44_FLAG], seed.as_slice()].concat());
        Zeroizing::new(Base64::encode(&bytes))
    }

    pub fn read_from_file(path: &Path) -> Result<Zeroizing<[u8; 32]>> {
        decode_seed(&Zeroizing::new(std::fs::read_to_string(path)?))
    }

    pub fn seed(&self) -> [u8; 32] {
        // Keep the value out of the panic messages.
        *self.seed.get_or_init(|| match &self.location {
            SeedLocation::InPlace { value } => {
                *decode_seed(value).unwrap_or_else(|e| panic!("Invalid seed: {e}"))
            }
            SeedLocation::File { path } => *Self::read_from_file(path)
                .unwrap_or_else(|e| panic!("Invalid seed file at path {:?}: {e}", path)),
        })
    }
}

fn decode_seed(base64: &str) -> Result<Zeroizing<[u8; 32]>> {
    let bytes = Zeroizing::new(Base64::decode(base64.trim()).map_err(|e| anyhow::anyhow!(e))?);
    let mut seed = Zeroizing::new([0; 32]);
    match bytes.split_first() {
        Some((&VALIDATOR_MLDSA44_FLAG, key)) if key.len() == seed.len() => {
            seed.copy_from_slice(key)
        }
        // Don't print the first byte: in a file without a flag it is part of the key.
        _ => anyhow::bail!(
            "not an ML-DSA-44 key, which is the flag {VALIDATOR_MLDSA44_FLAG:#04x} and a 32-byte \
             seed. Make one with `sui validator make-pq-network-key`"
        ),
    }
    Ok(seed)
}

/// Configurations which determine how we dump state debug info.
/// Debug info is dumped when a node forks.
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub struct StateDebugDumpConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dump_file_directory: Option<PathBuf>,
}

fn read_credential_from_path_or_literal(value: &str) -> Result<String, std::io::Error> {
    let path = Path::new(value);
    if path.exists() && path.is_file() {
        std::fs::read_to_string(path).map(|content| content.trim().to_string())
    } else {
        Ok(value.to_string())
    }
}

// Custom deserializer for remote store options that supports file paths or literal values
fn deserialize_remote_store_options<'de, D>(
    deserializer: D,
) -> Result<Vec<(String, String)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;

    let raw_options: Vec<(String, String)> = Vec::deserialize(deserializer)?;
    let mut processed_options = Vec::new();

    for (key, value) in raw_options {
        // GCS service_account keys expect a file path, not the file content
        // All other keys (AWS credentials, service_account_key) should read file content
        let is_service_account_path = matches!(
            key.as_str(),
            "google_service_account"
                | "service_account"
                | "google_service_account_path"
                | "service_account_path"
        );

        let processed_value = if is_service_account_path {
            value
        } else {
            match read_credential_from_path_or_literal(&value) {
                Ok(processed) => processed,
                Err(e) => {
                    return Err(D::Error::custom(format!(
                        "Failed to read credential for key '{}': {}",
                        key, e
                    )));
                }
            }
        };

        processed_options.push((key, processed_value));
    }

    Ok(processed_options)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::time::Duration;

    use consensus_config::PqNetworkKey;
    use fastcrypto::encoding::{Base64, Encoding};
    use fastcrypto::traits::KeyPair;
    use rand::{SeedableRng, rngs::StdRng};
    use sui_keys::keypair_file::{write_authority_keypair_to_file, write_keypair_to_file};
    use sui_types::base_types::{ObjectID, SuiAddress};
    use sui_types::crypto::{AuthorityKeyPair, NetworkKeyPair, SuiKeyPair, get_key_pair_from_rng};

    use super::{
        AuthorityStorePruningConfig, ConsensusTransactionPoolConfig,
        DEFAULT_MAX_PENDING_USER_BYTES, DEFAULT_STAGGERED_HELD_QUOTA_PERCENT,
        Ed25519FnDsa512KeyPair, ExecutionTimeObserverConfig, Genesis, OnceCell,
        PqNetworkKeyWithPath, SeedWithPath, StateArchiveConfig, VALIDATOR_MLDSA44_FLAG,
        WorkerKeyPair, WorkerKeyPairLocation, WorkerKeyPairWithPath, decode_seed,
    };
    use crate::NodeConfig;
    use fastcrypto::traits::EncodeDecodeBase64;

    #[test]
    fn serialize_genesis_from_file() {
        let g = Genesis::new_from_file("path/to/file");

        let s = serde_yaml::to_string(&g).unwrap();
        assert_eq!("---\ngenesis-file-location: path/to/file\n", s);
        let loaded_genesis: Genesis = serde_yaml::from_str(&s).unwrap();
        assert_eq!(g, loaded_genesis);
    }

    #[test]
    fn fullnode_template() {
        const TEMPLATE: &str = include_str!("../data/fullnode-template.yaml");

        let _template: NodeConfig = serde_yaml::from_str(TEMPLATE).unwrap();
    }

    /// Tests that a legacy validator config (captured on 12/06/2024) can be parsed.
    #[test]
    fn legacy_validator_config() {
        const FILE: &str = include_str!("../data/sui-node-legacy.yaml");

        let template: NodeConfig = serde_yaml::from_str(FILE).unwrap();
        assert_eq!(
            template
                .authority_store_pruning_config
                .rpc_store_bitmap_periodic_compaction_days,
            None
        );
    }

    #[test]
    fn priority_submission_defaults_off_and_deserializes() {
        let omitted: ConsensusTransactionPoolConfig = serde_yaml::from_str("{}").unwrap();
        assert!(omitted.priority_submission.allowed_senders.is_empty());

        let sender = SuiAddress::from(ObjectID::from_single_byte(7));
        let enabled: ConsensusTransactionPoolConfig = serde_yaml::from_str(&format!(
            "priority-submission:\n  allowed-senders:\n    - \"{sender}\""
        ))
        .unwrap();
        assert_eq!(
            enabled.priority_submission.allowed_senders,
            BTreeSet::from([sender])
        );
        assert_eq!(enabled.priority_submission.fastlane_quota_percent(), 50);
        assert!(enabled.validate().is_ok());

        // The default section is omitted when serialized, and a configured one round-trips.
        let serialized = serde_yaml::to_string(&omitted).unwrap();
        assert!(!serialized.contains("priority-submission"), "{serialized}");
        let round_trip: ConsensusTransactionPoolConfig =
            serde_yaml::from_str(&serde_yaml::to_string(&enabled).unwrap()).unwrap();
        assert_eq!(round_trip.priority_submission, enabled.priority_submission);

        for (percent, valid) in [(0, false), (1, true), (100, true), (101, false)] {
            let config: ConsensusTransactionPoolConfig = serde_yaml::from_str(&format!(
                "priority-submission:\n  fastlane-quota-percent: {percent}"
            ))
            .unwrap();
            assert_eq!(config.validate().is_ok(), valid, "percent {percent}");
        }
    }

    #[test]
    fn rpc_store_bitmap_periodic_compaction_days_override_deserializes() {
        assert_eq!(
            AuthorityStorePruningConfig::default().rpc_store_bitmap_periodic_compaction_days,
            None
        );

        let omitted: AuthorityStorePruningConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(omitted.rpc_store_bitmap_periodic_compaction_days, None);

        let disabled: AuthorityStorePruningConfig =
            serde_yaml::from_str("rpc-store-bitmap-periodic-compaction-days: 0").unwrap();
        assert_eq!(disabled.rpc_store_bitmap_periodic_compaction_days, Some(0));

        let configured: AuthorityStorePruningConfig =
            serde_yaml::from_str("rpc-store-bitmap-periodic-compaction-days: 17").unwrap();
        let serialized = serde_yaml::to_string(&configured).unwrap();
        let round_tripped: AuthorityStorePruningConfig = serde_yaml::from_str(&serialized).unwrap();
        assert_eq!(
            round_tripped.rpc_store_bitmap_periodic_compaction_days,
            Some(17)
        );
    }

    #[test]
    fn rpc_store_num_checkpoint_snapshots_to_retain_defaults_and_disable() {
        assert_eq!(
            AuthorityStorePruningConfig::default().rpc_store_num_checkpoint_snapshots_to_retain,
            15_000
        );

        let omitted: AuthorityStorePruningConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(omitted.rpc_store_num_checkpoint_snapshots_to_retain, 15_000);

        let disabled: AuthorityStorePruningConfig =
            serde_yaml::from_str("rpc-store-num-checkpoint-snapshots-to-retain: 0").unwrap();
        assert_eq!(disabled.rpc_store_num_checkpoint_snapshots_to_retain, 0);
        let serialized_disabled = serde_yaml::to_string(&disabled).unwrap();
        let round_tripped_disabled: AuthorityStorePruningConfig =
            serde_yaml::from_str(&serialized_disabled).unwrap();
        assert_eq!(
            round_tripped_disabled.rpc_store_num_checkpoint_snapshots_to_retain,
            0
        );

        let configured: AuthorityStorePruningConfig =
            serde_yaml::from_str("rpc-store-num-checkpoint-snapshots-to-retain: 42").unwrap();
        let serialized = serde_yaml::to_string(&configured).unwrap();
        let round_tripped: AuthorityStorePruningConfig = serde_yaml::from_str(&serialized).unwrap();
        assert_eq!(
            round_tripped.rpc_store_num_checkpoint_snapshots_to_retain,
            42
        );
    }

    #[test]
    fn max_queue_age_defaults_and_disable() {
        let default = ConsensusTransactionPoolConfig::default();
        assert_eq!(default.max_queue_age(), Some(Duration::from_secs(60)));

        let configured = ConsensusTransactionPoolConfig {
            max_queue_age_secs: Some(120),
            ..Default::default()
        };
        assert_eq!(configured.max_queue_age(), Some(Duration::from_secs(120)));

        let disabled = ConsensusTransactionPoolConfig {
            max_queue_age_secs: Some(0),
            ..Default::default()
        };
        assert_eq!(disabled.max_queue_age(), None);

        let parsed: ConsensusTransactionPoolConfig =
            serde_yaml::from_str("max-queue-age-secs: 0").unwrap();
        assert_eq!(parsed.max_queue_age(), None);
        let parsed: ConsensusTransactionPoolConfig =
            serde_yaml::from_str("max-queue-age-secs: 5").unwrap();
        assert_eq!(parsed.max_queue_age(), Some(Duration::from_secs(5)));
        let omitted: ConsensusTransactionPoolConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(omitted.max_queue_age(), Some(Duration::from_secs(60)));
    }

    #[test]
    fn max_pending_user_bytes_defaults_and_disable() {
        let default = ConsensusTransactionPoolConfig::default();
        assert_eq!(
            default.max_pending_user_bytes(),
            Some(DEFAULT_MAX_PENDING_USER_BYTES)
        );

        let configured = ConsensusTransactionPoolConfig {
            max_pending_user_bytes: Some(1024),
            ..Default::default()
        };
        assert_eq!(configured.max_pending_user_bytes(), Some(1024));

        let disabled = ConsensusTransactionPoolConfig {
            max_pending_user_bytes: Some(0),
            ..Default::default()
        };
        assert_eq!(disabled.max_pending_user_bytes(), None);
    }

    #[test]
    fn staggered_held_quota_percent_defaults() {
        let omitted: ConsensusTransactionPoolConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(
            omitted.staggered_held_quota_percent(),
            DEFAULT_STAGGERED_HELD_QUOTA_PERCENT
        );
        let parsed: ConsensusTransactionPoolConfig =
            serde_yaml::from_str("staggered-held-quota-percent: 100").unwrap();
        assert_eq!(parsed.staggered_held_quota_percent(), 100);
        parsed.validate().unwrap();
        omitted.validate().unwrap();

        for invalid in [0, 101] {
            let config = ConsensusTransactionPoolConfig {
                staggered_held_quota_percent: Some(invalid),
                ..Default::default()
            };
            assert!(config.validate().is_err(), "{invalid} was accepted");
        }
    }

    #[test]
    fn execution_time_observer_config_tracked_ids() {
        let omitted: ExecutionTimeObserverConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(omitted.object_utilization_metric_tracked_ids().count(), 0);

        let yaml = r#"
            object-utilization-metric-tracked-ids:
              "0x0000000000000000000000000000000000000000000000000000000000000005": sui-system-state
              "0xe05dafb5133bcffb8d59f4e12465dc0e9faeaa05e3e342a08fe135800e3e4407": deepbook-sui-usdc
        "#;
        let configured: ExecutionTimeObserverConfig = serde_yaml::from_str(yaml).unwrap();
        let tracked: Vec<_> = configured.object_utilization_metric_tracked_ids().collect();
        assert_eq!(tracked.len(), 2);
        assert_eq!(
            tracked[0],
            (&ObjectID::from_single_byte(5), "sui-system-state")
        );

        let serialized = serde_yaml::to_string(&configured).unwrap();
        let round_tripped: ExecutionTimeObserverConfig = serde_yaml::from_str(&serialized).unwrap();
        assert_eq!(
            round_tripped.object_utilization_metric_tracked_ids,
            configured.object_utilization_metric_tracked_ids
        );
    }

    #[test]
    fn load_key_pairs_to_node_config() {
        let protocol_key_pair: AuthorityKeyPair =
            get_key_pair_from_rng(&mut StdRng::from_seed([0; 32])).1;
        let worker_key_pair: NetworkKeyPair =
            get_key_pair_from_rng(&mut StdRng::from_seed([0; 32])).1;
        let network_key_pair: NetworkKeyPair =
            get_key_pair_from_rng(&mut StdRng::from_seed([0; 32])).1;

        write_authority_keypair_to_file(&protocol_key_pair, PathBuf::from("protocol.key")).unwrap();
        write_keypair_to_file(
            &SuiKeyPair::Ed25519(worker_key_pair.copy()),
            PathBuf::from("worker.key"),
        )
        .unwrap();
        write_keypair_to_file(
            &SuiKeyPair::Ed25519(network_key_pair.copy()),
            PathBuf::from("network.key"),
        )
        .unwrap();

        const TEMPLATE: &str = include_str!("../data/fullnode-template-with-path.yaml");
        let template: NodeConfig = serde_yaml::from_str(TEMPLATE).unwrap();
        assert_eq!(
            template.protocol_key_pair().public(),
            protocol_key_pair.public()
        );
        assert_eq!(
            template.network_key_pair().public(),
            network_key_pair.public()
        );
        assert_eq!(
            template.worker_key_pair().public(),
            worker_key_pair.public()
        );
    }

    // Base64 of the flag 0x0a and [7; 32].
    const PQ_SEED: &str = "CgcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcH";

    fn fullnode_template_with(yaml: &str) -> NodeConfig {
        const TEMPLATE: &str = include_str!("../data/fullnode-template.yaml");
        serde_yaml::from_str(&format!("{TEMPLATE}\n{yaml}")).unwrap()
    }

    fn pq_seed(config: &NodeConfig) -> Option<[u8; 32]> {
        config
            .pq_network_key()
            .map(|PqNetworkKey::MlDsa44(seed)| seed)
    }

    #[test]
    fn pq_network_key_yaml() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), format!("{PQ_SEED}\n")).unwrap();

        for location in [
            format!("value: {PQ_SEED}"),
            format!("path: {}", file.path().display()),
        ] {
            let config =
                fullnode_template_with(&format!("pq-network-key:\n  ml-dsa-44:\n    {location}\n"));
            assert_eq!(pq_seed(&config), Some([7; 32]), "{location}");
        }
    }

    #[test]
    fn pq_network_key_from_a_seed_round_trips() {
        let mut config = fullnode_template_with("");
        config.pq_network_key = Some(PqNetworkKeyWithPath::MlDsa44(SeedWithPath::new([7; 32])));

        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(yaml.contains(&format!(
            "pq-network-key:\n  ml-dsa-44:\n    value: {PQ_SEED}\n"
        )));
        let loaded: NodeConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(pq_seed(&loaded), Some([7; 32]));
    }

    #[test]
    fn absent_pq_network_key_is_none_and_is_not_serialized() {
        let config = fullnode_template_with("");
        assert_eq!(pq_seed(&config), None);
        assert!(
            !serde_yaml::to_string(&config)
                .unwrap()
                .contains("pq-network-key")
        );
    }

    // The keys of a node are in files next to each other. No other one reads as an ML-DSA-44 key.
    #[test]
    fn pq_network_key_refuses_other_key_files() {
        let mut rng = StdRng::from_seed([5; 32]);
        let protocol_key: AuthorityKeyPair = get_key_pair_from_rng(&mut rng).1;
        let network_key: NetworkKeyPair = get_key_pair_from_rng(&mut rng).1;
        for key in [
            protocol_key.encode_base64(),
            SuiKeyPair::Ed25519(network_key).encode_base64(),
            double_worker_key().encode_base64().to_string(),
            Base64::encode([VALIDATOR_MLDSA44_FLAG; 32]),
            String::new(),
        ] {
            let err = decode_seed(&key).unwrap_err().to_string();
            assert!(err.contains("not an ML-DSA-44 key"), "{err}");
        }
        assert!(AuthorityKeyPair::decode_base64(PQ_SEED).is_err());
        assert!(SuiKeyPair::decode_base64(PQ_SEED).is_err());
    }

    #[test]
    fn next_pq_network_key_yaml() {
        let config = fullnode_template_with(&format!(
            "next-pq-network-key:\n  ml-dsa-44:\n    value: {PQ_SEED}\n"
        ));
        assert_eq!(pq_seed(&config), None);
        let Some(PqNetworkKey::MlDsa44(seed)) = config.next_pq_network_key() else {
            panic!("the next key is not read");
        };
        assert_eq!(seed, *decode_seed(PQ_SEED).unwrap());
    }

    #[test]
    fn pq_network_key_debug_hides_the_seed() {
        let key = PqNetworkKeyWithPath::MlDsa44(SeedWithPath::new([7; 32]));
        assert_eq!(format!("{:#?}", key), "MlDsa44(..)");
    }

    #[test]
    fn pq_network_keys_lists_the_current_key_then_the_next() {
        let config = fullnode_template_with(&format!(
            "pq-network-key:\n  ml-dsa-44:\n    value: {PQ_SEED}\n\
             next-pq-network-key:\n  ml-dsa-44:\n    value: {}\n",
            *SeedWithPath::encode(&[8; 32])
        ));
        let seeds: Vec<_> = config
            .pq_network_keys()
            .into_iter()
            .map(|PqNetworkKey::MlDsa44(seed)| seed)
            .collect();
        assert_eq!(seeds, vec![[7; 32], [8; 32]]);
        assert_eq!(pq_seed(&config), Some([7; 32]));
    }

    fn double_worker_key() -> Ed25519FnDsa512KeyPair {
        let mut rng = StdRng::from_seed([5; 32]);
        Ed25519FnDsa512KeyPair::generate_with(NetworkKeyPair::generate(&mut rng), &mut rng)
    }

    // The worker key file can hold an Ed25519 key or an Ed25519 + FN-DSA-512 key, in place or in
    // a file. Only the double key gives consensus an FN-DSA-512 key.
    #[test]
    fn worker_key_pair_yaml() {
        let ed25519 = double_worker_key().ed25519().copy();
        let ed25519_value = SuiKeyPair::Ed25519(ed25519.copy()).encode_base64();
        let double_value = double_worker_key().encode_base64();
        for (value, fndsa512) in [
            (ed25519_value, None),
            (
                double_value,
                Some(double_worker_key().fndsa512().public().clone()),
            ),
        ] {
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), format!("{value}\n")).unwrap();
            for location in [
                format!("value: {value}"),
                format!("path: {}", file.path().display()),
            ] {
                let config = fullnode_template_with(&format!("worker-key-pair:\n  {location}\n"));
                assert_eq!(config.worker_key_pair().public(), ed25519.public());
                let protocol_key_pair = config.consensus_protocol_key_pair();
                assert_eq!(
                    protocol_key_pair.public(),
                    consensus_config::ProtocolPublicKey::new(ed25519.public().clone())
                );
                assert_eq!(
                    protocol_key_pair
                        .pq_key()
                        .map(consensus_config::PqProtocolKeyPair::public),
                    fndsa512
                        .clone()
                        .map(consensus_config::PqProtocolPublicKey::new)
                );
            }
        }
    }

    // A full node does not use its worker key, so a missing or bad key does not fail the read of
    // its config.
    #[test]
    fn worker_key_pair_is_read_when_first_used() {
        for location in ["path: /nonexistent/worker.key", "value: not-a-key"] {
            let config = fullnode_template_with(&format!("worker-key-pair:\n  {location}\n"));
            let read = std::panic::catch_unwind(|| {
                config.worker_key_pair.keypair();
            });
            assert!(read.is_err(), "{location}");
        }
    }

    #[test]
    fn double_worker_key_pair_round_trips() {
        let mut config = fullnode_template_with("");
        config.worker_key_pair =
            WorkerKeyPairWithPath::new(WorkerKeyPair::Ed25519FnDsa512(double_worker_key()));
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(yaml.contains(&format!(
            "worker-key-pair:\n  value: {}\n",
            double_worker_key().encode_base64()
        )));
        let loaded: NodeConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(loaded.consensus_protocol_key_pair().pq_key().is_some());
    }

    #[test]
    fn worker_key_pair_rejects_other_schemes_and_hides_the_key() {
        let secp256k1: SuiKeyPair =
            SuiKeyPair::Secp256k1(get_key_pair_from_rng(&mut StdRng::from_seed([5; 32])).1);
        assert!(WorkerKeyPair::decode_base64(&secp256k1.encode_base64()).is_err());

        let key = WorkerKeyPairWithPath::new(WorkerKeyPair::Ed25519FnDsa512(double_worker_key()));
        assert_eq!(format!("{key:?}"), "WorkerKeyPairWithPath(..)");
        let key = WorkerKeyPairWithPath {
            location: WorkerKeyPairLocation::File {
                path: PathBuf::from("worker.key"),
            },
            keypair: OnceCell::new(),
        };
        assert_eq!(
            format!("{key:?}"),
            "WorkerKeyPairWithPath(path: \"worker.key\")"
        );
    }

    #[test]
    fn test_remote_store_options_file_path_support() {
        // Create temporary credential files
        let temp_dir = std::env::temp_dir();
        let access_key_file = temp_dir.join("test_access_key");
        let secret_key_file = temp_dir.join("test_secret_key");

        std::fs::write(&access_key_file, "test_access_key_value").unwrap();
        std::fs::write(&secret_key_file, "test_secret_key_value\n").unwrap();

        let yaml_config = format!(
            r#"
object-store-config: null
concurrency: 5
ingestion-url: "https://example.com"
remote-store-options:
  - ["aws_access_key_id", "{}"]
  - ["aws_secret_access_key", "{}"]
  - ["literal_key", "literal_value"]
"#,
            access_key_file.to_string_lossy(),
            secret_key_file.to_string_lossy()
        );

        let config: StateArchiveConfig = serde_yaml::from_str(&yaml_config).unwrap();

        // Verify that file paths were resolved and literal values preserved
        assert_eq!(config.remote_store_options.len(), 3);

        let access_key_option = config
            .remote_store_options
            .iter()
            .find(|(key, _)| key == "aws_access_key_id")
            .unwrap();
        assert_eq!(access_key_option.1, "test_access_key_value");

        let secret_key_option = config
            .remote_store_options
            .iter()
            .find(|(key, _)| key == "aws_secret_access_key")
            .unwrap();
        assert_eq!(secret_key_option.1, "test_secret_key_value");

        let literal_option = config
            .remote_store_options
            .iter()
            .find(|(key, _)| key == "literal_key")
            .unwrap();
        assert_eq!(literal_option.1, "literal_value");

        // Clean up
        std::fs::remove_file(&access_key_file).ok();
        std::fs::remove_file(&secret_key_file).ok();
    }

    #[test]
    fn test_remote_store_options_literal_values_only() {
        let yaml_config = r#"
object-store-config: null
concurrency: 5
ingestion-url: "https://example.com"
remote-store-options:
  - ["aws_access_key_id", "literal_access_key"]
  - ["aws_secret_access_key", "literal_secret_key"]
"#;

        let config: StateArchiveConfig = serde_yaml::from_str(yaml_config).unwrap();

        assert_eq!(config.remote_store_options.len(), 2);
        assert_eq!(config.remote_store_options[0].1, "literal_access_key");
        assert_eq!(config.remote_store_options[1].1, "literal_secret_key");
    }

    #[test]
    fn test_remote_store_options_gcs_service_account_path_preserved() {
        let temp_dir = std::env::temp_dir();
        let service_account_file = temp_dir.join("test_service_account.json");
        let aws_key_file = temp_dir.join("test_aws_key");

        std::fs::write(&service_account_file, r#"{"type": "service_account"}"#).unwrap();
        std::fs::write(&aws_key_file, "aws_key_value").unwrap();

        let yaml_config = format!(
            r#"
object-store-config: null
concurrency: 5
ingestion-url: "gs://my-bucket"
remote-store-options:
  - ["service_account", "{}"]
  - ["google_service_account_path", "{}"]
  - ["aws_access_key_id", "{}"]
"#,
            service_account_file.to_string_lossy(),
            service_account_file.to_string_lossy(),
            aws_key_file.to_string_lossy()
        );

        let config: StateArchiveConfig = serde_yaml::from_str(&yaml_config).unwrap();

        assert_eq!(config.remote_store_options.len(), 3);

        // service_account should preserve the file path, not read the content
        let service_account_option = config
            .remote_store_options
            .iter()
            .find(|(key, _)| key == "service_account")
            .unwrap();
        assert_eq!(
            service_account_option.1,
            service_account_file.to_string_lossy()
        );

        // google_service_account_path should also preserve the file path
        let gcs_path_option = config
            .remote_store_options
            .iter()
            .find(|(key, _)| key == "google_service_account_path")
            .unwrap();
        assert_eq!(gcs_path_option.1, service_account_file.to_string_lossy());

        // AWS key should read the file content
        let aws_option = config
            .remote_store_options
            .iter()
            .find(|(key, _)| key == "aws_access_key_id")
            .unwrap();
        assert_eq!(aws_option.1, "aws_key_value");

        // Clean up
        std::fs::remove_file(&service_account_file).ok();
        std::fs::remove_file(&aws_key_file).ok();
    }

    mod intended_node_role_tests {
        use super::*;
        use crate::ConsensusConfig;
        use consensus_config::Parameters as ConsensusParameters;
        use fastcrypto::ed25519::Ed25519KeyPair;
        use sui_types::node_role::{FullNodeSyncMode, NodeRole};

        fn fullnode_template_config() -> NodeConfig {
            const TEMPLATE: &str = include_str!("../data/fullnode-template.yaml");
            serde_yaml::from_str(TEMPLATE).unwrap()
        }

        fn minimal_consensus_config() -> ConsensusConfig {
            ConsensusConfig {
                db_path: PathBuf::from("/tmp/consensus"),
                db_retention_epochs: None,
                db_pruner_period_secs: None,
                max_pending_transactions: None,
                parameters: Default::default(),
                listen_address: None,
                external_address: None,
            }
        }

        fn consensus_config_with_observer_peers() -> ConsensusConfig {
            let mut config = minimal_consensus_config();
            let kp = Ed25519KeyPair::generate(&mut StdRng::from_seed([0; 32]));
            let peer = consensus_config::PeerRecord {
                public_key: consensus_config::NetworkPublicKey::new(kp.public().clone()),
                address: "/ip4/127.0.0.1/udp/8080".parse().unwrap(),
            };
            let mut params = ConsensusParameters::default();
            params.observer.peers = vec![peer];
            config.parameters = Some(params);
            config
        }

        #[test]
        fn validator_with_consensus_config() {
            let mut config = fullnode_template_config();
            config.consensus_config = Some(minimal_consensus_config());
            config.fullnode_sync_mode = None;

            assert_eq!(config.intended_node_role(), NodeRole::Validator);
        }

        #[test]
        fn fullnode_explicit_state_sync() {
            let mut config = fullnode_template_config();
            config.consensus_config = None;
            config.fullnode_sync_mode = Some(FullNodeSyncMode::StateSyncOnly);

            assert_eq!(
                config.intended_node_role(),
                NodeRole::FullNode(FullNodeSyncMode::StateSyncOnly)
            );
        }

        #[test]
        fn fullnode_implicit_state_sync() {
            let mut config = fullnode_template_config();
            config.consensus_config = None;
            config.fullnode_sync_mode = None;

            assert_eq!(
                config.intended_node_role(),
                NodeRole::FullNode(FullNodeSyncMode::StateSyncOnly)
            );
        }

        #[test]
        fn fullnode_consensus_observer() {
            let mut config = fullnode_template_config();
            config.consensus_config = Some(consensus_config_with_observer_peers());
            config.fullnode_sync_mode = Some(FullNodeSyncMode::ConsensusObserver);

            assert_eq!(
                config.intended_node_role(),
                NodeRole::FullNode(FullNodeSyncMode::ConsensusObserver)
            );
        }

        #[test]
        #[should_panic(
            expected = "Consensus config should not be set for a StateSyncOnly full node"
        )]
        fn state_sync_with_consensus_config_panics() {
            let mut config = fullnode_template_config();
            config.consensus_config = Some(minimal_consensus_config());
            config.fullnode_sync_mode = Some(FullNodeSyncMode::StateSyncOnly);

            config.intended_node_role();
        }

        #[test]
        #[should_panic(expected = "Observer peers must be configured")]
        fn observer_without_peers_panics() {
            let mut config = fullnode_template_config();
            config.consensus_config = Some(minimal_consensus_config());
            config.fullnode_sync_mode = Some(FullNodeSyncMode::ConsensusObserver);

            config.intended_node_role();
        }
    }
}

// RunWithRange is used to specify the ending epoch/checkpoint to process.
// this is intended for use with disaster recovery debugging and verification workflows, never in normal operations
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum RunWithRange {
    Epoch(EpochId),
    Checkpoint(CheckpointSequenceNumber),
}

impl RunWithRange {
    // is epoch_id > RunWithRange::Epoch
    pub fn is_epoch_gt(&self, epoch_id: EpochId) -> bool {
        matches!(self, RunWithRange::Epoch(e) if epoch_id > *e)
    }

    pub fn matches_checkpoint(&self, seq_num: CheckpointSequenceNumber) -> bool {
        matches!(self, RunWithRange::Checkpoint(seq) if *seq == seq_num)
    }

    pub fn into_checkpoint_bound(self) -> Option<CheckpointSequenceNumber> {
        match self {
            RunWithRange::Epoch(_) => None,
            RunWithRange::Checkpoint(seq) => Some(seq),
        }
    }
}
