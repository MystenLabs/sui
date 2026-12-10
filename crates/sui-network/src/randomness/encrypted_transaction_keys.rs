// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Derivation of encrypted transaction keys from the random beacon's key shares.
//!
//! The key of an encrypted transaction is the threshold BLS signature on its identity message.
//! A validator sends its partial signatures for the transactions of a commit only after its
//! consensus handler requests the keys, which happens once the commit is processed.
//!
//! Every validator computes the identity messages of a commit from the commit, so messages only
//! carry the commit round and the signatures, in commit order. Share indices are known from the
//! DKG output. Partial signatures from peers are kept until the local request arrives.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use anemo::PeerId;
use fastcrypto::groups::bls12381::G1Element;
use fastcrypto::serde_helpers::ToFromByteArray;
use fastcrypto_threshold::tbls::ThresholdBls;
use fastcrypto_threshold::types::{ShareIndex, ThresholdBls12381MinSig};
use mysten_common::ZipDebugEqIteratorExt;
use mysten_metrics::spawn_monitored_task;
use mysten_network::anemo_ext::{NetworkExt, WaitingPeer};
use serde::{Deserialize, Serialize};
use sui_types::base_types::AuthorityName;
use sui_types::committee::EpochId;
use sui_types::crypto::{RandomnessPartialSignature, RandomnessSignature};
use sui_types::encrypted_transaction::{BeaconPublicKey, ID_TAG};
use sui_types::messages_consensus::Round;
use tokio::sync::{OnceCell, oneshot};
use tracing::{debug, warn};

use super::{RandomnessClient, RandomnessEventLoop};

/// The size of a compressed signature.
const SIGNATURE_LENGTH: usize = 48;
/// Number of commits whose keys are kept for peers that are behind. Peers that are further
/// behind read the keys from checkpoints.
const MAX_REQUESTED_COMMITS: usize = 1_000;
/// Bounds on the partial signatures that are buffered for each peer before the local request.
const MAX_BUFFERED_COMMITS_PER_PEER: usize = 200;
const MAX_BUFFERED_KEYS_PER_COMMIT: usize = 100;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendEncryptedTransactionKeySharesRequest {
    pub(super) epoch: EpochId,
    pub(super) commit_round: Round,
    pub(super) kind: KeyMessageKind,
    /// Compressed signatures. For partial signatures, the signatures on the first identity come
    /// first, ordered by share index.
    pub(super) signatures: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum KeyMessageKind {
    PartialSignatures,
    /// Partial signatures from a peer that still lacks the keys. A peer that has the keys
    /// replies with them.
    RetriedPartialSignatures,
    Keys,
}

/// The partial signatures of one peer, for each identity of a commit.
type PeerPartials = Vec<Vec<RandomnessPartialSignature>>;

/// The state of the current epoch.
#[derive(Default)]
pub(super) struct EncryptedTransactionKeyState {
    requested: BTreeMap<Round, RequestedKeys>,
    /// Partial signatures for commits that the consensus handler has not processed yet.
    buffered: HashMap<PeerId, BTreeMap<Round, Vec<u8>>>,
}

struct RequestedKeys {
    id_messages: Vec<Vec<u8>>,
    partials: HashMap<PeerId, PeerPartials>,
    keys: Arc<OnceCell<Vec<RandomnessSignature>>>,
    waiters: Vec<oneshot::Sender<Vec<RandomnessSignature>>>,
    send_task: tokio::task::JoinHandle<()>,
}

impl Drop for RequestedKeys {
    fn drop(&mut self) {
        self.send_task.abort();
    }
}

impl RequestedKeys {
    fn verify(&self, beacon_pk: &BeaconPublicKey, keys: &[RandomnessSignature]) -> bool {
        self.id_messages
            .iter()
            .zip_debug_eq(keys)
            .all(|(id, key)| ThresholdBls12381MinSig::verify(beacon_pk, id, key).is_ok())
    }

    /// Returns `None` until there are enough partial signatures.
    fn aggregate(&self, threshold: u16) -> Option<Vec<RandomnessSignature>> {
        (0..self.id_messages.len())
            .map(|index| {
                let partials = self.partials.values().flat_map(move |peer| &peer[index]);
                ThresholdBls12381MinSig::aggregate(threshold, partials).ok()
            })
            .collect()
    }

    fn complete(&mut self, keys: Vec<RandomnessSignature>) {
        for waiter in self.waiters.drain(..) {
            let _ = waiter.send(keys.clone());
        }
        self.partials.clear();
        let _ = self.keys.set(keys);
        debug!("derived encrypted transaction keys");
    }
}

fn parse_signatures(bytes: &[u8]) -> Option<Vec<RandomnessSignature>> {
    bytes
        .chunks(SIGNATURE_LENGTH)
        .map(|chunk| G1Element::from_byte_array(chunk.try_into().ok()?).ok())
        .collect()
}

fn serialize_signatures<'a>(signatures: impl Iterator<Item = &'a RandomnessSignature>) -> Vec<u8> {
    signatures
        .flat_map(|signature| signature.to_byte_array())
        .collect()
}

/// Parses the partial signatures of a peer that holds `share_ids`, for `num_ids` identities.
fn parse_partials(bytes: &[u8], share_ids: &[ShareIndex], num_ids: usize) -> Option<PeerPartials> {
    if bytes.len() != SIGNATURE_LENGTH * share_ids.len() * num_ids {
        return None;
    }
    let mut signatures = parse_signatures(bytes)?.into_iter();
    Some(
        (0..num_ids)
            .map(|_| {
                share_ids
                    .iter()
                    .map(|index| RandomnessPartialSignature {
                        index: *index,
                        value: signatures.next().expect("the length was checked"),
                    })
                    .collect()
            })
            .collect(),
    )
}

impl RandomnessEventLoop {
    pub(super) fn derive_encrypted_transaction_keys(
        &mut self,
        epoch: EpochId,
        commit_round: Round,
        id_messages: Vec<Vec<u8>>,
        waiter: oneshot::Sender<Vec<RandomnessSignature>>,
    ) {
        if !id_messages.iter().all(|id| id.starts_with(ID_TAG)) {
            warn!("BUG: refusing to derive an encrypted transaction key for a malformed identity");
            return;
        }
        // The epoch's DKG output arrives before the first request, because the consensus handler
        // accepts encrypted transactions only after DKG. Nodes that are not in the committee
        // never get it, and read keys from checkpoints.
        let Some(dkg_output) = self.dkg_output.as_ref().filter(|_| epoch == self.epoch) else {
            debug!("not deriving encrypted transaction keys without the DKG output of {epoch}");
            return;
        };

        let state = &mut self.encrypted_transaction_keys;
        if let Some(requested) = state.requested.get_mut(&commit_round) {
            match requested.keys.get() {
                Some(keys) => {
                    let _ = waiter.send(keys.clone());
                }
                None => requested.waiters.push(waiter),
            }
            return;
        }

        // A validator without shares sends an empty list. It receives the partial signatures of
        // its peers, or the keys from a peer that has them.
        let own_partials: PeerPartials = id_messages
            .iter()
            .map(|id| {
                ThresholdBls12381MinSig::partial_sign_batch(dkg_output.shares.iter().flatten(), id)
            })
            .collect();
        let signatures =
            serialize_signatures(own_partials.iter().flatten().map(|partial| &partial.value));
        let mut partials = HashMap::from([(self.network.peer_id(), own_partials)]);
        for (peer_id, commits) in &mut state.buffered {
            // Commits are requested in order, so earlier ones are not needed anymore.
            *commits = commits.split_off(&commit_round);
            let Some(bytes) = commits.remove(&commit_round) else {
                continue;
            };
            let share_ids = self
                .peer_share_ids
                .as_ref()
                .and_then(|ids| ids.get(peer_id))
                .map_or(&[][..], |ids| ids);
            match parse_partials(&bytes, share_ids, id_messages.len()) {
                Some(peer_partials) => {
                    partials.insert(*peer_id, peer_partials);
                }
                None => warn!("malformed encrypted transaction key shares from peer {peer_id}"),
            }
        }

        let keys = Arc::new(OnceCell::new());
        let task = send_encrypted_transaction_key_shares_task(
            self.name,
            self.network.clone(),
            self.config.partial_signature_retry_interval(),
            self.authority_info.clone(),
            SendEncryptedTransactionKeySharesRequest {
                epoch,
                commit_round,
                kind: KeyMessageKind::PartialSignatures,
                signatures,
            },
            keys.clone(),
        );
        let send_task = spawn_monitored_task!(task);
        state.requested.insert(
            commit_round,
            RequestedKeys {
                id_messages,
                partials,
                keys,
                waiters: vec![waiter],
                send_task,
            },
        );
        if state.requested.len() > MAX_REQUESTED_COMMITS {
            state.requested.pop_first();
        }
        debug!("sending encrypted transaction key shares");
        self.maybe_aggregate_encrypted_transaction_keys(commit_round);
    }

    pub(super) fn receive_encrypted_transaction_key_shares(
        &mut self,
        peer_id: PeerId,
        request: SendEncryptedTransactionKeySharesRequest,
    ) {
        let SendEncryptedTransactionKeySharesRequest {
            epoch,
            commit_round,
            kind,
            signatures,
        } = request;
        let Some(dkg_output) = self.dkg_output.as_ref().filter(|_| epoch == self.epoch) else {
            debug!("ignoring encrypted transaction key shares for epoch {epoch}");
            return;
        };
        let Some(share_ids) = self
            .peer_share_ids
            .as_ref()
            .and_then(|ids| ids.get(&peer_id))
        else {
            debug!("received encrypted transaction key shares from unknown peer {peer_id}");
            return;
        };
        let state = &mut self.encrypted_transaction_keys;
        let Some(requested) = state.requested.get_mut(&commit_round) else {
            let keys_length = SIGNATURE_LENGTH * share_ids.len();
            let commits = state.buffered.entry(peer_id).or_default();
            if kind == KeyMessageKind::Keys
                || signatures.is_empty()
                || signatures.len() > keys_length * MAX_BUFFERED_KEYS_PER_COMMIT
                || (commits.len() >= MAX_BUFFERED_COMMITS_PER_PEER
                    && !commits.contains_key(&commit_round))
            {
                debug!("not buffering encrypted transaction key shares from peer {peer_id}");
                return;
            }
            commits.insert(commit_round, signatures);
            return;
        };

        match (requested.keys.get(), kind) {
            (Some(keys), KeyMessageKind::RetriedPartialSignatures) => {
                let request = SendEncryptedTransactionKeySharesRequest {
                    epoch,
                    commit_round,
                    kind: KeyMessageKind::Keys,
                    signatures: serialize_signatures(keys.iter()),
                };
                let peer = self.network.waiting_peer(peer_id);
                spawn_monitored_task!(send(peer, request));
            }
            (Some(_), _) => (),
            (None, KeyMessageKind::Keys) => {
                let beacon_pk = dkg_output.vss_pk.c0();
                let expected_length = SIGNATURE_LENGTH * requested.id_messages.len();
                let keys = (signatures.len() == expected_length)
                    .then(|| parse_signatures(&signatures))
                    .flatten();
                match keys {
                    Some(keys) if requested.verify(&beacon_pk, &keys) => requested.complete(keys),
                    _ => warn!("received invalid encrypted transaction keys from peer {peer_id}"),
                }
            }
            (None, _) => {
                let num_ids = requested.id_messages.len();
                let Some(partials) = parse_partials(&signatures, share_ids, num_ids) else {
                    warn!("malformed encrypted transaction key shares from peer {peer_id}");
                    return;
                };
                requested.partials.insert(peer_id, partials);
                self.maybe_aggregate_encrypted_transaction_keys(commit_round);
            }
        }
    }

    fn maybe_aggregate_encrypted_transaction_keys(&mut self, commit_round: Round) {
        let Some(vss_pk) = self.dkg_output.as_ref().map(|output| &output.vss_pk) else {
            return;
        };
        let Some(requested) = self
            .encrypted_transaction_keys
            .requested
            .get_mut(&commit_round)
        else {
            return;
        };
        let Some(keys) = requested.aggregate(self.aggregation_threshold) else {
            return; // wait for more shares
        };
        if requested.verify(&vss_pk.c0(), &keys) {
            requested.complete(keys);
            return;
        }
        let id_messages = &requested.id_messages;
        let num_peers = requested.partials.len();
        requested.partials.retain(|peer_id, partials| {
            let valid = id_messages
                .iter()
                .zip_debug_eq(partials)
                .all(|(id, partials)| {
                    ThresholdBls12381MinSig::partial_verify_batch(
                        vss_pk,
                        id,
                        partials.iter(),
                        &mut rand::thread_rng(),
                    )
                    .is_ok()
                });
            if !valid {
                warn!("received invalid encrypted transaction key shares from peer {peer_id}");
            }
            valid
        });
        if requested.partials.len() < num_peers {
            self.maybe_aggregate_encrypted_transaction_keys(commit_round);
        }
    }
}

const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// Sends this node's partial signatures to every peer until the keys are known. It sends them at
/// least once, because other validators may need them.
async fn send_encrypted_transaction_key_shares_task(
    name: AuthorityName,
    network: anemo::Network,
    retry_interval: Duration,
    authority_info: Arc<HashMap<AuthorityName, (PeerId, fastcrypto_threshold::nodes::PartyId)>>,
    mut request: SendEncryptedTransactionKeySharesRequest,
    keys: Arc<OnceCell<Vec<RandomnessSignature>>>,
) {
    let peers: Vec<_> = authority_info
        .iter()
        .filter(|(peer_name, _)| **peer_name != name)
        .map(|(_, (peer_id, _))| network.waiting_peer(*peer_id))
        .collect();
    loop {
        let sends = peers.iter().map(|peer| send(peer.clone(), request.clone()));
        futures::future::join_all(sends).await;
        tokio::time::sleep(retry_interval).await;
        if keys.initialized() {
            return;
        }
        request.kind = KeyMessageKind::RetriedPartialSignatures;
    }
}

async fn send(peer: WaitingPeer, request: SendEncryptedTransactionKeySharesRequest) {
    let request = anemo::Request::new(request).with_timeout(SEND_TIMEOUT);
    if RandomnessClient::new(peer)
        .send_encrypted_transaction_key_shares(request)
        .await
        .is_err()
    {
        debug!("failed to send encrypted transaction key shares");
    }
}
