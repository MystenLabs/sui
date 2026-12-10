// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::net::{TcpListener, TcpStream};

use fastcrypto::traits::{KeyPair as _, ToFromBytes as _};
use mysten_network::Multiaddr;
use rand::{SeedableRng as _, rngs::StdRng};

use crate::{
    Authority, AuthorityName, Committee, Epoch, NetworkKeyPair, PqKeyPair, PqScheme,
    ProtocolKeyPair, Stake,
};

/// Creates a committee for local testing, and the corresponding key pairs for the authorities.
pub fn local_committee_and_keys(
    epoch: Epoch,
    authorities_stake: Vec<Stake>,
) -> (Committee, Vec<(NetworkKeyPair, ProtocolKeyPair)>) {
    local_committee_and_keys_with_test_options(epoch, authorities_stake, true)
}

pub fn local_committee_and_keys_with_test_options(
    epoch: Epoch,
    authorities_stake: Vec<Stake>,
    unused_port: bool,
) -> (Committee, Vec<(NetworkKeyPair, ProtocolKeyPair)>) {
    let num_authorities = authorities_stake.len();
    let (committee, keys) = local_committee_and_all_keys(
        epoch,
        authorities_stake,
        unused_port,
        &vec![false; num_authorities],
    );
    let keys = keys
        .into_iter()
        .map(|(network, protocol, _)| (network, protocol))
        .collect();
    (committee, keys)
}

/// Creates a committee for local testing in which authority `i` has a post-quantum key if
/// `has_pq_key[i]` is true. Returns the post-quantum key pairs next to the other key pairs.
pub fn local_committee_and_keys_with_pq_keys(
    epoch: Epoch,
    authorities_stake: Vec<Stake>,
    has_pq_key: &[bool],
) -> (
    Committee,
    Vec<(NetworkKeyPair, ProtocolKeyPair, Option<PqKeyPair>)>,
) {
    local_committee_and_all_keys(epoch, authorities_stake, true, has_pq_key)
}

fn local_committee_and_all_keys(
    epoch: Epoch,
    authorities_stake: Vec<Stake>,
    unused_port: bool,
    has_pq_key: &[bool],
) -> (
    Committee,
    Vec<(NetworkKeyPair, ProtocolKeyPair, Option<PqKeyPair>)>,
) {
    assert_eq!(authorities_stake.len(), has_pq_key.len());
    let mut authorities = vec![];
    let mut key_pairs = vec![];
    let mut rng = StdRng::from_seed([0; 32]);
    // A separate generator keeps the other keys identical to committees without PQ keys.
    let mut pq_rng = StdRng::from_seed([1; 32]);
    for (i, stake) in authorities_stake.into_iter().enumerate() {
        let authority_keypair = fastcrypto::bls12381::min_sig::BLS12381KeyPair::generate(&mut rng);
        let protocol_keypair = ProtocolKeyPair::generate(&mut rng);
        let network_keypair = NetworkKeyPair::generate(&mut rng);
        let pq_keypair = has_pq_key[i].then(|| PqKeyPair::generate(PqScheme::MlDsa65, &mut pq_rng));
        authorities.push(Authority {
            stake,
            address: if unused_port {
                get_available_local_address()
            } else {
                "/ip4/127.0.0.1/udp/8081".parse().unwrap()
            },
            hostname: format!("test_host_{i}").to_string(),
            authority_name: AuthorityName::from_bytes(authority_keypair.public().as_bytes()),
            protocol_key: protocol_keypair.public(),
            network_key: network_keypair.public(),
            pq_key: pq_keypair.as_ref().map(PqKeyPair::public),
        });
        key_pairs.push((network_keypair, protocol_keypair, pq_keypair));
    }

    let committee = Committee::new(epoch, authorities);
    (committee, key_pairs)
}

/// Returns a local address with an ephemeral port.
fn get_available_local_address() -> Multiaddr {
    let host = "127.0.0.1";
    let port = get_available_port(host);
    format!("/ip4/{}/udp/{}", host, port).parse().unwrap()
}

/// Returns an ephemeral, available port. On unix systems, the port returned will be in the
/// TIME_WAIT state ensuring that the OS won't hand out this port for some grace period.
/// Callers should be able to bind to this port given they use SO_REUSEADDR.
fn get_available_port(host: &str) -> u16 {
    const MAX_PORT_RETRIES: u32 = 1000;

    for _ in 0..MAX_PORT_RETRIES {
        if let Ok(port) = get_ephemeral_port(host) {
            return port;
        }
    }

    panic!("Error: could not find an available port");
}

fn get_ephemeral_port(host: &str) -> std::io::Result<u16> {
    // Request a random available port from the OS
    let listener = TcpListener::bind((host, 0))?;
    let addr = listener.local_addr()?;

    // Create and accept a connection (which we'll promptly drop) in order to force the port
    // into the TIME_WAIT state, ensuring that the port will be reserved from some limited
    // amount of time (roughly 60s on some Linux systems)
    let _sender = TcpStream::connect(addr)?;
    let _incoming = listener.accept()?;

    Ok(addr.port())
}
