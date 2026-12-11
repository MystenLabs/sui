// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::{AtomicU64, Ordering};

use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
use sui_types::base_types::SuiAddress;
use sui_types::crypto::{AccountKeyPair, SuiKeyPair, get_key_pair};

static PQ_ACCOUNT_FRACTION_BITS: AtomicU64 = AtomicU64::new(0);
static ACCOUNTS_CREATED: AtomicU64 = AtomicU64::new(0);

/// Sets the fraction of accounts created by `new_account_key_pair` that sign with ML-DSA-65.
/// The rest sign with Ed25519.
pub fn set_pq_account_fraction(fraction: f64) {
    assert!(
        (0.0..=1.0).contains(&fraction),
        "pq account fraction must be in [0, 1], got {fraction}"
    );
    PQ_ACCOUNT_FRACTION_BITS.store(fraction.to_bits(), Ordering::Relaxed);
}

pub fn pq_account_fraction() -> f64 {
    f64::from_bits(PQ_ACCOUNT_FRACTION_BITS.load(Ordering::Relaxed))
}

/// Creates the key of a new benchmark account. Account `n` signs with ML-DSA-65 when
/// `floor((n + 1) * f) > floor(n * f)`, so that every prefix of the created accounts holds
/// the configured fraction `f` of ML-DSA-65 accounts, rounded down.
pub fn new_account_key_pair() -> (SuiAddress, SuiKeyPair) {
    let n = ACCOUNTS_CREATED.fetch_add(1, Ordering::Relaxed);
    if is_pq_account(n, pq_account_fraction()) {
        let (address, keypair) = get_key_pair::<MLDSA65KeyPair>();
        (address, SuiKeyPair::MLDSA65(keypair))
    } else {
        let (address, keypair) = get_key_pair::<AccountKeyPair>();
        (address, SuiKeyPair::Ed25519(keypair))
    }
}

fn is_pq_account(n: u64, fraction: f64) -> bool {
    let n = n as f64;
    ((n + 1.0) * fraction).floor() > (n * fraction).floor()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pq_accounts(count: u64, fraction: f64) -> usize {
        (0..count).filter(|n| is_pq_account(*n, fraction)).count()
    }

    #[test]
    fn pq_account_fraction_holds_for_every_prefix() {
        assert_eq!(pq_accounts(100, 0.0), 0);
        assert_eq!(pq_accounts(100, 1.0), 100);
        for count in 1..=200 {
            assert_eq!(pq_accounts(count, 0.25), (count / 4) as usize);
            assert_eq!(pq_accounts(count, 0.5), (count / 2) as usize);
        }
    }

    #[test]
    fn new_account_key_pair_address_matches_key() {
        set_pq_account_fraction(0.5);
        let schemes: Vec<_> = (0..4)
            .map(|_| {
                let (address, keypair) = new_account_key_pair();
                assert_eq!(address, SuiAddress::from(&keypair.public()));
                keypair.public().scheme()
            })
            .collect();
        assert!(schemes.contains(&sui_types::crypto::SignatureScheme::MLDSA65));
        assert!(schemes.contains(&sui_types::crypto::SignatureScheme::ED25519));
    }
}
