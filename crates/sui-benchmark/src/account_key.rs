// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
use sui_protocol_config::ProtocolConfig;
use sui_types::base_types::SuiAddress;
use sui_types::crypto::{AccountKeyPair, SuiKeyPair, get_key_pair};
use tracing::warn;

use crate::workloads::GroupID;

const PARTS_PER_MILLION: u64 = 1_000_000;

/// The fraction is kept in parts per million so that the prefix counts below are exact integers.
static PQ_ACCOUNT_FRACTION_PPM: AtomicU64 = AtomicU64::new(0);

/// Setup accounts sign only the transactions that prepare a workload, such as publishing a
/// package or creating shared objects. Load accounts sign the workload's transactions during
/// the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AccountRole {
    Setup,
    Load,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AccountCounts {
    pub created: u64,
    pub pq: u64,
}

/// Accounts are counted per workload, benchmark group and role, so that the load accounts of
/// each workload hold their own share of ML-DSA-65 accounts no matter how many accounts were
/// created before them.
static ACCOUNTS: Mutex<BTreeMap<(GroupID, &'static str, AccountRole), AccountCounts>> =
    Mutex::new(BTreeMap::new());

/// Sets the fraction of accounts created by `AccountKeys` that sign with ML-DSA-65. The rest
/// sign with Ed25519.
pub fn set_pq_account_fraction(fraction: f64) {
    assert!(
        (0.0..=1.0).contains(&fraction),
        "pq account fraction must be in [0, 1], got {fraction}"
    );
    let ppm = (fraction * PARTS_PER_MILLION as f64).round() as u64;
    PQ_ACCOUNT_FRACTION_PPM.store(ppm, Ordering::Relaxed);
}

pub fn pq_account_fraction() -> f64 {
    PQ_ACCOUNT_FRACTION_PPM.load(Ordering::Relaxed) as f64 / PARTS_PER_MILLION as f64
}

/// Creates the account keys of one workload in one benchmark group.
#[derive(Clone, Copy, Debug)]
pub struct AccountKeys {
    workload: &'static str,
    group: GroupID,
}

impl AccountKeys {
    pub fn new(workload: &'static str, group: GroupID) -> Self {
        Self { workload, group }
    }

    /// Creates the key of a new `role` account. Account `n` of a workload, group and role signs
    /// with ML-DSA-65 when `ceil((n + 1) * f) > ceil(n * f)`, so that every prefix of N such
    /// accounts holds `ceil(N * f)` ML-DSA-65 accounts, with `f` rounded to parts per million.
    /// The count rounds up so that a workload with few accounts still signs with ML-DSA-65 when
    /// `f > 0`.
    pub fn new_key_pair(&self, role: AccountRole) -> (SuiAddress, SuiKeyPair) {
        new_account_key_pair(self.group, self.workload, role)
    }
}

fn new_account_key_pair(
    group: GroupID,
    workload: &'static str,
    role: AccountRole,
) -> (SuiAddress, SuiKeyPair) {
    let pq = {
        let mut accounts = ACCOUNTS.lock().unwrap();
        let counts = accounts.entry((group, workload, role)).or_default();
        let pq = is_pq_account(
            counts.created,
            PQ_ACCOUNT_FRACTION_PPM.load(Ordering::Relaxed),
        );
        counts.created += 1;
        counts.pq += pq as u64;
        pq
    };
    let (address, keypair) = if pq {
        let (address, keypair) = get_key_pair::<MLDSA65KeyPair>();
        (address, SuiKeyPair::MLDSA65(keypair))
    } else {
        let (address, keypair) = get_key_pair::<AccountKeyPair>();
        (address, SuiKeyPair::Ed25519(keypair))
    };
    #[cfg(msim)]
    WORKLOAD_BY_ADDRESS
        .lock()
        .unwrap()
        .insert(address, (workload, role));
    (address, keypair)
}

/// Records the workload and role of every benchmark account, so that simtests can attribute
/// transactions to workloads.
#[cfg(msim)]
static WORKLOAD_BY_ADDRESS: Mutex<BTreeMap<SuiAddress, (&'static str, AccountRole)>> =
    Mutex::new(BTreeMap::new());

#[cfg(msim)]
pub fn workload_of(address: &SuiAddress) -> Option<(&'static str, AccountRole)> {
    WORKLOAD_BY_ADDRESS.lock().unwrap().get(address).copied()
}

#[cfg(test)]
fn account_counts(group: GroupID, workload: &'static str, role: AccountRole) -> AccountCounts {
    ACCOUNTS
        .lock()
        .unwrap()
        .get(&(group, workload, role))
        .copied()
        .unwrap_or_default()
}

/// Reports how many setup and load accounts of each workload sign with ML-DSA-65, and warns
/// about a workload whose load accounts are too few to hold any Ed25519 account at the
/// configured fraction. The report goes to stderr, next to the benchmark's other reports,
/// because the stress binary logs only warnings by default.
pub fn report_account_schemes() {
    let fraction = pq_account_fraction();
    if fraction == 0.0 {
        return;
    }
    for ((group, workload, role), counts) in ACCOUNTS.lock().unwrap().iter() {
        eprintln!(
            "group {group} {workload}: {} of {} {role:?} accounts sign with ML-DSA-65 (pq account fraction {fraction})",
            counts.pq, counts.created
        );
        if has_no_ed25519_load_account(*role, counts, fraction) {
            warn!(
                "group {group} {workload} has too few load accounts to sign with a {fraction} share of ML-DSA-65 accounts: {} of {} load accounts sign with ML-DSA-65",
                counts.pq, counts.created
            );
        }
    }
}

fn has_no_ed25519_load_account(role: AccountRole, counts: &AccountCounts, fraction: f64) -> bool {
    role == AccountRole::Load && counts.pq == counts.created && fraction < 1.0
}

/// Fails when `fraction` asks for ML-DSA-65 accounts but the network's protocol version does
/// not accept ML-DSA-65 signatures.
pub fn check_network_accepts_pq_accounts(
    fraction: f64,
    protocol_config: Option<&ProtocolConfig>,
) -> anyhow::Result<()> {
    if fraction == 0.0 {
        return Ok(());
    }
    let protocol_config = protocol_config.context("system state has no protocol config")?;
    anyhow::ensure!(
        protocol_config.mldsa65_auth(),
        "--pq-account-fraction is {fraction}, but this network does not accept ML-DSA-65 signatures at protocol version {}",
        protocol_config.version.as_u64()
    );
    Ok(())
}

fn is_pq_account(n: u64, ppm: u64) -> bool {
    let (n, ppm, scale) = (n as u128, ppm as u128, PARTS_PER_MILLION as u128);
    ((n + 1) * ppm).div_ceil(scale) > (n * ppm).div_ceil(scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sui_protocol_config::{Chain, ProtocolVersion};
    use sui_types::crypto::SignatureScheme;

    fn pq_accounts(count: u64, ppm: u64) -> u64 {
        (0..count).filter(|n| is_pq_account(*n, ppm)).count() as u64
    }

    #[test]
    fn pq_account_fraction_holds_for_every_prefix() {
        for ppm in [0, 250_000, 500_000, 580_000, 700_000, 333_333, 1_000_000] {
            for count in 1..=500 {
                assert_eq!(
                    pq_accounts(count, ppm),
                    (count * ppm).div_ceil(PARTS_PER_MILLION)
                );
            }
        }
    }

    #[test]
    fn small_workloads_get_at_least_the_fraction() {
        assert_eq!(pq_accounts(1, 250_000), 1);
        assert_eq!(pq_accounts(2, 250_000), 1);
        assert_eq!(pq_accounts(5, 250_000), 2);
        assert_eq!(pq_accounts(5, 0), 0);
        assert_eq!(pq_accounts(5, 1_000_000), 5);
    }

    #[test]
    fn accounts_are_counted_per_group_workload_and_role() {
        set_pq_account_fraction(0.5);
        let mut schemes = vec![];
        let a0 = AccountKeys::new("test_workload_a", 0);
        let a1 = AccountKeys::new("test_workload_a", 1);
        let b0 = AccountKeys::new("test_workload_b", 0);
        for _ in 0..4 {
            a0.new_key_pair(AccountRole::Setup);
            for keys in [a0, a1, b0] {
                let (address, keypair) = keys.new_key_pair(AccountRole::Load);
                assert_eq!(address, SuiAddress::from(&keypair.public()));
                schemes.push(keypair.public().scheme());
            }
        }
        a0.new_key_pair(AccountRole::Setup);
        assert!(schemes.contains(&SignatureScheme::MLDSA65));
        assert!(schemes.contains(&SignatureScheme::ED25519));
        assert_eq!(
            account_counts(0, "test_workload_a", AccountRole::Setup),
            AccountCounts { created: 5, pq: 3 }
        );
        for (group, workload) in [
            (0, "test_workload_a"),
            (1, "test_workload_a"),
            (0, "test_workload_b"),
        ] {
            assert_eq!(
                account_counts(group, workload, AccountRole::Load),
                AccountCounts { created: 4, pq: 2 }
            );
        }
        set_pq_account_fraction(0.0);
    }

    #[test]
    fn warns_when_every_load_account_signs_with_ml_dsa() {
        let all_pq = AccountCounts { created: 1, pq: 1 };
        let mixed = AccountCounts { created: 4, pq: 1 };
        assert!(has_no_ed25519_load_account(
            AccountRole::Load,
            &all_pq,
            0.25
        ));
        assert!(!has_no_ed25519_load_account(
            AccountRole::Load,
            &all_pq,
            1.0
        ));
        assert!(!has_no_ed25519_load_account(
            AccountRole::Setup,
            &all_pq,
            0.25
        ));
        assert!(!has_no_ed25519_load_account(
            AccountRole::Load,
            &mixed,
            0.25
        ));
    }

    #[test]
    fn network_check_rejects_ml_dsa_on_networks_without_it() {
        let without = ProtocolConfig::get_for_version(ProtocolVersion::new(1), Chain::Mainnet);
        let with = ProtocolConfig::get_for_max_version_UNSAFE();
        assert!(!without.mldsa65_auth());
        assert!(with.mldsa65_auth());
        assert!(check_network_accepts_pq_accounts(0.25, Some(&with)).is_ok());
        assert!(check_network_accepts_pq_accounts(0.25, Some(&without)).is_err());
        assert!(check_network_accepts_pq_accounts(0.25, None).is_err());
        assert!(check_network_accepts_pq_accounts(0.0, Some(&without)).is_ok());
    }
}
