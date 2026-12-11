// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Antithesis test branches only, never merge. Puts test ML-DSA-44 keys on record for the
//! validators in `RECORDS`, so consensus TLS runs with them without any genesis or config change.
//! Every node holds its own test key (see `NodeConfig::pq_network_key`).

use std::collections::BTreeMap;

use consensus_config::{Committee, PqNetworkPublicKey, antithesis_test_pq_seed};

// Which variants a run uses depends on `RECORDS`.
#[allow(dead_code)]
#[derive(Clone, Copy)]
enum Record {
    /// The key the validator holds.
    Own,
    /// A key it doesn't hold, like after a botched rotation: it shows its Ed25519 cert and gets
    /// refused.
    Other,
    None,
}

/// What is on record for each validator, by its place in the committee. Two keyed, one not, and
/// one with a key it doesn't hold, which gets left out.
const RECORDS: [Record; 4] = [Record::Own, Record::Own, Record::None, Record::Other];

pub fn with_test_records(committee: Committee) -> Committee {
    let records: BTreeMap<_, _> = committee
        .authorities()
        .zip(RECORDS)
        .filter_map(|((_, authority), record)| {
            let tag: &[u8] = match record {
                Record::Own => b"own",
                Record::Other => b"other",
                Record::None => return None,
            };
            let seed = antithesis_test_pq_seed(&authority.network_key, tag);
            let sui_tls::AuthPublicKey::MlDsa44(key) =
                sui_tls::AuthPrivateKey::MlDsa44(seed).public_key();
            Some((
                authority.network_key.clone(),
                PqNetworkPublicKey::MlDsa44(key),
            ))
        })
        .collect();
    committee.with_pq_network_keys(&records)
}
