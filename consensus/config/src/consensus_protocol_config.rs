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

/// Multi-leader commits on the v2 fault model (3f+1). A round can commit several leaders,
/// which are selected by `LeaderScheduleV3` and decided with the v2 3-round commit rule.
/// Block format, thresholds and transaction finalization stay v2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiLeaderConfig {
    /// The authorities allowed to lead are the top scoring ones that together hold at least
    /// this percentage of total stake. The set of allowed authorities only changes on commits,
    /// so when they hold no more than the stake which can be faulty, consensus can stall
    /// without recovering.
    pub leader_stake_share_pct: u64,
    /// When set, the allowed authorities lead in turns instead of all in every round.
    pub rotation: Option<LeaderRotationConfig>,
}

/// Splits the authorities allowed to lead into groups, which lead in turns by round number.
/// The turn of a group does not depend on commits. So a group which is entirely faulty holds
/// back only its own rounds, and a group can hold less stake than can be faulty. The allowed
/// authorities together must still hold more.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaderRotationConfig {
    /// Every group holds at least this percentage of total stake.
    pub group_stake_share_pct: u64,
    /// Number of consecutive rounds which one group leads.
    pub rounds_per_group: u32,
}

impl LeaderRotationConfig {
    pub fn new(group_stake_share_pct: u64, rounds_per_group: u32) -> Self {
        assert!(
            (1..=100).contains(&group_stake_share_pct),
            "group stake share must be a percentage between 1 and 100, got {group_stake_share_pct}"
        );
        assert!(rounds_per_group >= 1, "a group must lead at least 1 round");
        Self {
            group_stake_share_pct,
            rounds_per_group,
        }
    }
}

impl MultiLeaderConfig {
    /// PROTOTYPE: environment variable for the leader stake share, for networks that are
    /// neither mainnet nor testnet. When it is not set, the share is
    /// `DEFAULT_LEADER_STAKE_SHARE_PCT`. The value 0 turns multi-leader commits off. Every
    /// validator of the network must use the same value from the start of the epoch.
    pub const ENV_LEADER_STAKE_SHARE_PCT: &'static str = "SUI_CONSENSUS_MULTI_LEADER_STAKE_PCT";
    /// PROTOTYPE: leader stake share which applies when `ENV_LEADER_STAKE_SHARE_PCT` is not set.
    pub const DEFAULT_LEADER_STAKE_SHARE_PCT: u64 = 40;
    /// PROTOTYPE: environment variable which turns the rotation of leader groups on. It is
    /// not valid when multi-leader commits are turned off.
    pub const ENV_GROUP_STAKE_SHARE_PCT: &'static str =
        "SUI_CONSENSUS_MULTI_LEADER_GROUP_STAKE_PCT";
    /// PROTOTYPE: environment variable for the rounds one group leads. The default is 1. It
    /// is only valid together with `ENV_GROUP_STAKE_SHARE_PCT`.
    pub const ENV_ROUNDS_PER_GROUP: &'static str = "SUI_CONSENSUS_MULTI_LEADER_ROUNDS_PER_GROUP";

    pub fn new(leader_stake_share_pct: u64) -> Self {
        assert!(
            (1..=100).contains(&leader_stake_share_pct),
            "leader stake share must be a percentage between 1 and 100, got {leader_stake_share_pct}"
        );
        Self {
            leader_stake_share_pct,
            rotation: None,
        }
    }

    pub fn with_rotation(mut self, rotation: LeaderRotationConfig) -> Self {
        assert!(
            rotation.group_stake_share_pct <= self.leader_stake_share_pct,
            "a group cannot hold more stake ({}%) than all allowed leaders ({}%)",
            rotation.group_stake_share_pct,
            self.leader_stake_share_pct
        );
        self.rotation = Some(rotation);
        self
    }

    // A value that cannot be used must not fall back to another mode silently: the node would
    // then disagree with the rest of the network on the commit sequence. So every value which
    // is set but invalid, or set without the variable it depends on, stops the node.
    fn from_env() -> Option<Self> {
        let leader_stake_share_pct = Self::env_integer(Self::ENV_LEADER_STAKE_SHARE_PCT);
        let group_stake_share_pct = Self::env_integer(Self::ENV_GROUP_STAKE_SHARE_PCT);
        let rounds_per_group = Self::env_integer(Self::ENV_ROUNDS_PER_GROUP);

        let leader_stake_share_pct =
            leader_stake_share_pct.unwrap_or(Self::DEFAULT_LEADER_STAKE_SHARE_PCT);
        if leader_stake_share_pct == 0 {
            assert!(
                group_stake_share_pct.is_none() && rounds_per_group.is_none(),
                "{} and {} cannot be set when {} is 0",
                Self::ENV_GROUP_STAKE_SHARE_PCT,
                Self::ENV_ROUNDS_PER_GROUP,
                Self::ENV_LEADER_STAKE_SHARE_PCT
            );
            return None;
        }
        let config = Self::new(leader_stake_share_pct);

        let Some(group_stake_share_pct) = group_stake_share_pct else {
            assert!(
                rounds_per_group.is_none(),
                "{} needs {} to be set",
                Self::ENV_ROUNDS_PER_GROUP,
                Self::ENV_GROUP_STAKE_SHARE_PCT
            );
            return Some(config);
        };
        let rounds_per_group = u32::try_from(rounds_per_group.unwrap_or(1))
            .unwrap_or_else(|e| panic!("{} is out of range: {e}", Self::ENV_ROUNDS_PER_GROUP));
        Some(config.with_rotation(LeaderRotationConfig::new(
            group_stake_share_pct,
            rounds_per_group,
        )))
    }

    fn env_integer(name: &str) -> Option<u64> {
        let value = std::env::var(name).ok()?;
        Some(
            value
                .trim()
                .parse::<u64>()
                .unwrap_or_else(|e| panic!("{name} must be an integer, got {value:?}: {e}")),
        )
    }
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
    /// When set and `enable_v3` is off, commits can hold several leaders of one round while
    /// the rest of the protocol stays v2.
    multi_leader: Option<MultiLeaderConfig>,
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
            multi_leader: None,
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
            // PROTOTYPE: there is no protocol config flag yet, see `MultiLeaderConfig`.
            multi_leader: if chain == ChainType::Unknown && !enable_v3 {
                MultiLeaderConfig::from_env()
            } else {
                None
            },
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
            multi_leader: None,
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

    pub fn multi_leader(&self) -> Option<&MultiLeaderConfig> {
        self.multi_leader.as_ref()
    }

    /// Whether a commit can hold several leaders of one round. Such commits are built by
    /// `FlexCommitter` from the leaders that `LeaderScheduleV3` allows, with v3 or with
    /// multi-leader on v2.
    pub fn multi_leader_commits(&self) -> bool {
        self.enable_v3 || self.multi_leader.is_some()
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

    pub fn set_multi_leader_for_testing(&mut self, val: Option<MultiLeaderConfig>) {
        self.multi_leader = val;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEADER: &str = MultiLeaderConfig::ENV_LEADER_STAKE_SHARE_PCT;
    const GROUP: &str = MultiLeaderConfig::ENV_GROUP_STAKE_SHARE_PCT;
    const ROUNDS: &str = MultiLeaderConfig::ENV_ROUNDS_PER_GROUP;

    /// Sets exactly the given multi-leader variables in the environment of the process.
    fn set_env(vars: &[(&str, &str)]) {
        // SAFETY: `multi_leader_config_from_env` is the only test of this crate which reads
        // or writes these variables, and it calls this function from one thread.
        unsafe {
            for name in [LEADER, GROUP, ROUNDS] {
                std::env::remove_var(name);
            }
            for (name, value) in vars {
                std::env::set_var(name, value);
            }
        }
    }

    fn config_for(chain: ChainType, enable_v3: bool) -> ConsensusProtocolConfig {
        ConsensusProtocolConfig::new(
            1, chain, 1024, 1024, 8, 60, false, true, None, 30, enable_v3, 300, 12, true,
        )
    }

    #[test]
    fn multi_leader_config_from_env() {
        let groups = |leader_share, group_share, rounds| {
            MultiLeaderConfig::new(leader_share)
                .with_rotation(LeaderRotationConfig::new(group_share, rounds))
        };

        // Without the variables, multi-leader commits use the default leader stake share.
        set_env(&[]);
        assert_eq!(
            MultiLeaderConfig::from_env(),
            Some(MultiLeaderConfig::new(
                MultiLeaderConfig::DEFAULT_LEADER_STAKE_SHARE_PCT
            ))
        );
        assert!(config_for(ChainType::Unknown, false).multi_leader_commits());

        // A leader stake share of 0 turns multi-leader commits off.
        set_env(&[(LEADER, "0")]);
        assert_eq!(MultiLeaderConfig::from_env(), None);
        assert_eq!(config_for(ChainType::Unknown, false).multi_leader(), None);

        // Valid settings.
        let valid = [
            (vec![(LEADER, "40")], MultiLeaderConfig::new(40)),
            (vec![(GROUP, "25")], groups(40, 25, 1)),
            (vec![(LEADER, " 70 "), (GROUP, "25")], groups(70, 25, 1)),
            (
                vec![(LEADER, "70"), (GROUP, "25"), (ROUNDS, "3")],
                groups(70, 25, 3),
            ),
            (vec![(LEADER, "100"), (GROUP, "100")], groups(100, 100, 1)),
        ];
        for (vars, expected) in valid {
            set_env(&vars);
            assert_eq!(MultiLeaderConfig::from_env(), Some(expected), "{vars:?}");
        }

        // The variables only apply to a chain which is neither mainnet nor testnet, and not
        // together with v3.
        set_env(&[(LEADER, "70"), (GROUP, "25")]);
        assert_eq!(
            config_for(ChainType::Unknown, false).multi_leader(),
            Some(&groups(70, 25, 1))
        );
        assert!(config_for(ChainType::Unknown, false).multi_leader_commits());
        assert_eq!(config_for(ChainType::Mainnet, false).multi_leader(), None);
        assert_eq!(config_for(ChainType::Testnet, false).multi_leader(), None);
        assert_eq!(config_for(ChainType::Unknown, true).multi_leader(), None);
        assert!(!config_for(ChainType::Mainnet, false).multi_leader_commits());

        // A setting which cannot be used stops the node instead of changing the mode.
        let invalid = [
            vec![(LEADER, "forty")],
            vec![(LEADER, "101")],
            vec![(LEADER, "")],
            // Group settings when multi-leader commits are off, and rounds without the group
            // share.
            vec![(LEADER, "0"), (GROUP, "25")],
            vec![(LEADER, "0"), (ROUNDS, "2")],
            vec![(ROUNDS, "2")],
            vec![(LEADER, "70"), (ROUNDS, "2")],
            // A group cannot hold more stake than all allowed leaders.
            vec![(LEADER, "30"), (GROUP, "40")],
            vec![(LEADER, "70"), (GROUP, "0")],
            vec![(LEADER, "70"), (GROUP, "25"), (ROUNDS, "0")],
            vec![(LEADER, "70"), (GROUP, "25"), (ROUNDS, "one")],
        ];
        for vars in invalid {
            set_env(&vars);
            assert!(
                std::panic::catch_unwind(MultiLeaderConfig::from_env).is_err(),
                "{vars:?} must be refused"
            );
        }

        set_env(&[]);
    }
}
