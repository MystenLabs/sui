// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

/// Identifies the chain of the network.
/// Mirrors `sui_protocol_config::Chain`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChainType {
    #[default]
    Unknown,
    Testnet,
    Mainnet,
}

/// Protocol configuration values that consensus reads. This is a standalone
/// struct so that `consensus-core` does not depend on `sui-protocol-config`
/// (and transitively on the Move VM).
#[derive(Clone, Debug)]
pub struct ConsensusProtocolConfig {
    protocol_version: u64,
    chain: ChainType,
    max_transaction_size_bytes: u64,
    max_transactions_in_block_bytes: u64,
    max_num_transactions_in_block: u64,
    gc_depth: u32,
    /// Whether validators emit slim (ancestor-compressed) blocks on the block
    /// subscription stream.
    slim_block_propagation_enabled: bool,
    transaction_voting_enabled: bool,
    num_leaders_per_round: Option<usize>,
    bad_nodes_stake_threshold: u64,
    /// Whether to enable V3 logic.
    enable_v3: bool,
    /// Number of recent commits retained for leader schedule sliding-window scoring.
    leader_schedule_window_size: u32,
    /// Number of commit indices that use the same Mysticeti v3 leader schedule.
    leader_schedule_update_interval: u32,
    /// Whether the linearizer orders each committed sub-dag's blocks within a round by a hash
    /// seeded from the leader digest, instead of by authority index.
    shuffle_commit_blocks: bool,
    /// Whether consensus TLS takes the certificate of a separate ML-DSA-44 key.
    tls_pq_auth: bool,
    /// Whether consensus TLS refuses the certificate of every validator's network key.
    tls_pq_auth_only: bool,
}

impl Default for ConsensusProtocolConfig {
    fn default() -> Self {
        Self {
            protocol_version: 0,
            chain: ChainType::Unknown,
            max_transaction_size_bytes: 256 * 1024,
            max_transactions_in_block_bytes: if cfg!(msim) { 256 * 1024 } else { 512 * 1024 },
            max_num_transactions_in_block: if cfg!(msim) { 8 } else { 512 },
            gc_depth: 0,
            slim_block_propagation_enabled: false,
            transaction_voting_enabled: false,
            num_leaders_per_round: None,
            bad_nodes_stake_threshold: 0,
            enable_v3: false,
            leader_schedule_window_size: 600,
            leader_schedule_update_interval: 60,

            shuffle_commit_blocks: false,
            tls_pq_auth: false,
            tls_pq_auth_only: false,
        }
    }
}

impl ConsensusProtocolConfig {
    pub fn new(
        protocol_version: u64,
        chain: ChainType,
        max_transaction_size_bytes: u64,
        max_transactions_in_block_bytes: u64,
        max_num_transactions_in_block: u64,
        gc_depth: u32,
        slim_block_propagation_enabled: bool,
        transaction_voting_enabled: bool,
        num_leaders_per_round: Option<usize>,
        bad_nodes_stake_threshold: u64,
        enable_v3: bool,
        leader_schedule_window_size: u32,
        leader_schedule_update_interval: u32,
        shuffle_commit_blocks: bool,
        tls_pq_auth: bool,
        tls_pq_auth_only: bool,
    ) -> Self {
        Self {
            protocol_version,
            chain,
            max_transaction_size_bytes,
            max_transactions_in_block_bytes,
            max_num_transactions_in_block,
            gc_depth,
            slim_block_propagation_enabled,
            transaction_voting_enabled,
            num_leaders_per_round,
            bad_nodes_stake_threshold,
            enable_v3,
            leader_schedule_window_size,
            leader_schedule_update_interval,
            shuffle_commit_blocks,
            tls_pq_auth,
            tls_pq_auth_only,
        }
    }

    /// Returns a config with all features enabled and reasonable defaults
    /// for use in tests.
    pub fn for_testing() -> Self {
        Self {
            protocol_version: u64::MAX,
            chain: ChainType::Unknown,
            max_transaction_size_bytes: 256 * 1024,
            max_transactions_in_block_bytes: if cfg!(msim) { 256 * 1024 } else { 512 * 1024 },
            max_num_transactions_in_block: if cfg!(msim) { 8 } else { 512 },
            gc_depth: if cfg!(msim) { 6 } else { 60 },
            slim_block_propagation_enabled: false,
            transaction_voting_enabled: true,
            num_leaders_per_round: Some(1),
            bad_nodes_stake_threshold: 30,
            enable_v3: false,
            leader_schedule_window_size: 600,
            leader_schedule_update_interval: 60,

            shuffle_commit_blocks: true,
            tls_pq_auth: true,
            // Test committees have no keys on record, so this would leave every validator out.
            tls_pq_auth_only: false,
        }
    }

    // Getter methods

    pub fn protocol_version(&self) -> u64 {
        self.protocol_version
    }

    pub fn chain(&self) -> ChainType {
        self.chain
    }

    pub fn max_transaction_size_bytes(&self) -> u64 {
        self.max_transaction_size_bytes
    }

    pub fn max_transactions_in_block_bytes(&self) -> u64 {
        self.max_transactions_in_block_bytes
    }

    pub fn max_num_transactions_in_block(&self) -> u64 {
        self.max_num_transactions_in_block
    }

    pub fn gc_depth(&self) -> u32 {
        self.gc_depth
    }

    pub fn slim_block_propagation_enabled(&self) -> bool {
        self.slim_block_propagation_enabled
    }

    pub fn transaction_voting_enabled(&self) -> bool {
        self.transaction_voting_enabled
    }

    pub fn num_leaders_per_round(&self) -> Option<usize> {
        self.num_leaders_per_round
    }

    pub fn bad_nodes_stake_threshold(&self) -> u64 {
        self.bad_nodes_stake_threshold
    }

    pub fn enable_v3(&self) -> bool {
        self.enable_v3
    }

    // Clamped to ≥ 1: downstream code (LeaderScheduleV3) uses these as window
    // sizes and modulus operands, so a 0 config would divide by zero or be
    // an empty window. Treat 0 as "effectively 1" instead of panicking.
    pub fn leader_schedule_window_size(&self) -> u32 {
        self.leader_schedule_window_size.max(1)
    }

    pub fn leader_schedule_update_interval(&self) -> u32 {
        self.leader_schedule_update_interval.max(1)
    }

    pub fn shuffle_commit_blocks(&self) -> bool {
        self.shuffle_commit_blocks
    }

    pub fn tls_pq_auth(&self) -> bool {
        self.tls_pq_auth
    }

    pub fn tls_pq_auth_only(&self) -> bool {
        self.tls_pq_auth_only
    }

    // Test setter methods

    pub fn set_gc_depth_for_testing(&mut self, val: u32) {
        self.gc_depth = val;
    }

    pub fn set_slim_block_propagation_enabled_for_testing(&mut self, val: bool) {
        self.slim_block_propagation_enabled = val;
    }

    pub fn set_transaction_voting_enabled_for_testing(&mut self, val: bool) {
        self.transaction_voting_enabled = val;
    }

    pub fn set_max_transaction_size_bytes_for_testing(&mut self, val: u64) {
        self.max_transaction_size_bytes = val;
    }

    pub fn set_max_transactions_in_block_bytes_for_testing(&mut self, val: u64) {
        self.max_transactions_in_block_bytes = val;
    }

    pub fn set_max_num_transactions_in_block_for_testing(&mut self, val: u64) {
        self.max_num_transactions_in_block = val;
    }

    pub fn set_bad_nodes_stake_threshold_for_testing(&mut self, val: u64) {
        self.bad_nodes_stake_threshold = val;
    }

    pub fn set_num_leaders_per_round_for_testing(&mut self, val: Option<usize>) {
        self.num_leaders_per_round = val;
    }

    pub fn set_enable_v3_for_testing(&mut self, val: bool) {
        self.enable_v3 = val;
    }

    pub fn set_leader_schedule_window_size_for_testing(&mut self, val: u32) {
        self.leader_schedule_window_size = val;
    }

    pub fn set_leader_schedule_update_interval_for_testing(&mut self, val: u32) {
        self.leader_schedule_update_interval = val;
    }

    pub fn set_shuffle_commit_blocks_for_testing(&mut self, val: bool) {
        self.shuffle_commit_blocks = val;
    }

    pub fn set_tls_pq_auth_for_testing(&mut self, val: bool) {
        self.tls_pq_auth = val;
    }

    pub fn set_tls_pq_auth_only_for_testing(&mut self, val: bool) {
        self.tls_pq_auth_only = val;
    }
}
