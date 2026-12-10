// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use consensus_config::{
    Authority, AuthorityName, Committee, NetworkKeyPair, ProtocolKeyPair, Stake,
};
use fastcrypto::traits::{KeyPair as _, ToFromBytes as _};
use insta::assert_yaml_snapshot;
use mysten_network::Multiaddr;
use rand::{SeedableRng as _, rngs::StdRng};

// Committee is not sent over network or stored on disk itself, but some of its fields are.
// So this test can still be useful to detect accidental format changes.
fn test_authorities(num_of_authorities: u64) -> Vec<Authority> {
    let mut authorities = Vec::new();
    let mut rng = StdRng::from_seed([9; 32]);
    for i in 1..=num_of_authorities {
        let authority_keypair = fastcrypto::bls12381::min_sig::BLS12381KeyPair::generate(&mut rng);
        let protocol_keypair = ProtocolKeyPair::generate(&mut rng);
        let network_keypair = NetworkKeyPair::generate(&mut rng);
        authorities.push(Authority {
            stake: i as Stake,
            address: Multiaddr::empty(),
            hostname: "test_host".to_string(),
            authority_name: AuthorityName::from_bytes(authority_keypair.public().as_bytes()),
            protocol_key: protocol_keypair.public(),
            network_key: network_keypair.public(),
            pq_key: None,
        });
    }
    authorities
}

#[test]
fn committee_snapshot_matches() {
    let committee = Committee::new(100, test_authorities(10));

    assert_yaml_snapshot!("committee", committee)
}

#[test]
fn committee_v3_snapshot_matches() {
    let committee = Committee::new_v3(100, test_authorities(10), 5, 5);

    assert_yaml_snapshot!("committee_v3", committee)
}

#[test]
fn local_committee_with_pq_keys_keeps_other_keys() {
    let (plain, plain_keys) = consensus_config::local_committee_and_keys(0, vec![1; 4]);
    let (with_pq, pq_keys) = consensus_config::local_committee_and_keys_with_pq_keys(
        0,
        vec![1; 4],
        &[true, false, true, false],
    );

    for i in 0..4 {
        let a = &plain.authorities_slice()[i];
        let b = &with_pq.authorities_slice()[i];
        let (_, plain_protocol) = &plain_keys[i];
        let (_, protocol, pq) = &pq_keys[i];
        assert_eq!(a.protocol_key, b.protocol_key);
        assert_eq!(a.authority_name, b.authority_name);
        assert_eq!(plain_protocol.public(), protocol.public());
        assert!(a.pq_key.is_none());
        assert_eq!(b.pq_key.is_some(), i % 2 == 0);
        assert_eq!(b.pq_key, pq.as_ref().map(|kp| kp.public()));
    }
}
