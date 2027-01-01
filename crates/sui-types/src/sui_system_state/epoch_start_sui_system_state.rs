// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use enum_dispatch::enum_dispatch;
use std::collections::{BTreeMap, HashMap};

use crate::base_types::{AuthorityName, EpochId, SuiAddress};
use crate::committee::{Committee, CommitteeWithNetworkMetadata, NetworkMetadata, StakeUnit};
use crate::crypto::{AuthorityPublicKey, NetworkPublicKey};
use crate::multiaddr::Multiaddr;
use crate::sui_system_state::validator_pq_pubkey::{
    CommitteePqPublicKeys, ValidatorPqPubkeyRole, ValidatorPqPublicKey,
};
use anemo::PeerId;
use consensus_config::{Authority, Committee as ConsensusCommittee, PqNetworkPublicKey};
use mysten_common::{ZipDebugEqIteratorExt, fatal};
use serde::{Deserialize, Serialize};
use sui_protocol_config::{ProtocolConfig, ProtocolVersion};
use tracing::{error, info, warn};

#[enum_dispatch]
pub trait EpochStartSystemStateTrait {
    fn epoch(&self) -> EpochId;
    fn protocol_version(&self) -> ProtocolVersion;
    fn reference_gas_price(&self) -> u64;
    fn safe_mode(&self) -> bool;
    fn epoch_start_timestamp_ms(&self) -> u64;
    fn epoch_duration_ms(&self) -> u64;
    fn get_validator_addresses(&self) -> Vec<SuiAddress>;
    fn get_sui_committee(&self) -> Committee;
    fn get_sui_committee_with_network_metadata(&self) -> CommitteeWithNetworkMetadata;
    fn get_consensus_committee(&self) -> ConsensusCommittee;
    /// The consensus committee in which each validator with an Ed25519 + FN-DSA-512 Worker key
    /// signs its blocks with both halves of that key. The key counts only while its Ed25519 half
    /// is the worker key of the validator.
    fn get_consensus_committee_with_pq_block_keys(&self) -> ConsensusCommittee;
    /// `committee` with, if `consensus_pq_network_keys` is on, each validator's Network-role
    /// post-quantum key as its key on record, for consensus TLS.
    fn add_pq_network_keys(
        &self,
        committee: ConsensusCommittee,
        protocol_config: &ProtocolConfig,
    ) -> ConsensusCommittee;

    /// Returns the consensus committee with the Network-role keys that `add_pq_network_keys`
    /// adds. The consensus address prober uses it.
    fn get_consensus_committee_with_pq_network_keys(
        &self,
        protocol_config: &ProtocolConfig,
    ) -> ConsensusCommittee {
        self.add_pq_network_keys(self.get_consensus_committee(), protocol_config)
    }
    fn get_validator_as_p2p_peers(&self, excluding_self: AuthorityName)
    -> Vec<(PeerId, Multiaddr)>;
    fn get_authority_names_to_peer_ids(&self) -> HashMap<AuthorityName, PeerId>;
    fn get_authority_names_to_hostnames(&self) -> HashMap<AuthorityName, String>;
    /// The post-quantum public key that `authority` uses for `role` in this epoch, if it has one.
    fn get_pq_public_key(
        &self,
        authority: &AuthorityName,
        role: ValidatorPqPubkeyRole,
    ) -> Option<&ValidatorPqPublicKey>;
    /// Whether `authority` has a key for `role` on record that this binary cannot parse.
    fn has_unparsed_pq_public_key(
        &self,
        authority: &AuthorityName,
        role: ValidatorPqPubkeyRole,
    ) -> bool;
    /// The post-quantum Network key that `authority` used in the previous epoch, if it uses
    /// another one in this epoch. `None` also after a rotation if `p2p_pq_auth` was off in both
    /// epochs, if `authority` rotated its `narwhal_network_pubkey` too, if this binary cannot parse
    /// the previous key, or if the state comes from a formal snapshot.
    fn get_previous_pq_network_key(
        &self,
        authority: &AuthorityName,
    ) -> Option<&ValidatorPqPublicKey>;
    /// The post-quantum Network keys of each validator that has one in this epoch, by the
    /// `PeerId` that the validator has in this epoch. A validator that rotated its key at the
    /// start of this epoch is listed twice, first with the new key, if
    /// `get_previous_pq_network_key` has the key that it replaced.
    fn get_peer_ids_to_pq_network_keys(&self) -> Vec<(PeerId, ValidatorPqPublicKey)>;
}

/// This type captures the minimum amount of information from SuiSystemState, and from the
/// dynamic fields under it, needed by a validator to run the protocol. This allows us to
/// decouple from the actual SuiSystemState type, and hence
/// do not need to evolve it when we upgrade the SuiSystemState type.
/// Evolving EpochStartSystemState is also a lot easier in that we could add optional fields
/// and fill them with None for older versions. When we absolutely must delete fields, we could
/// also add new db tables to store the new version. This is OK because we only store one copy of
/// this as part of EpochStartConfiguration for the most recent epoch in the db.
#[derive(Serialize, Deserialize, Debug, Eq, PartialEq)]
#[enum_dispatch(EpochStartSystemStateTrait)]
pub enum EpochStartSystemState {
    V1(EpochStartSystemStateV1),
    V2(EpochStartSystemStateV2),
}

impl EpochStartSystemState {
    pub fn new_v1(
        epoch: EpochId,
        protocol_version: u64,
        reference_gas_price: u64,
        safe_mode: bool,
        epoch_start_timestamp_ms: u64,
        epoch_duration_ms: u64,
        active_validators: Vec<EpochStartValidatorInfoV1>,
    ) -> Self {
        Self::V1(EpochStartSystemStateV1 {
            epoch,
            protocol_version,
            reference_gas_price,
            safe_mode,
            epoch_start_timestamp_ms,
            epoch_duration_ms,
            active_validators,
        })
    }

    /// Sets the post-quantum public keys that the validators of the committee use in this
    /// epoch. A validator has no entry for a role that it has no key for.
    ///
    /// A state without keys is a `V1` state, so that a node binary that does not know `V2` can
    /// read the state that a committee without keys stores.
    pub(crate) fn with_validator_pq_pubkeys(
        self,
        validator_pq_pubkeys: CommitteePqPublicKeys,
    ) -> Self {
        let state = match self {
            Self::V1(state) => state,
            Self::V2(state) => state.state,
        };
        if validator_pq_pubkeys.is_empty() {
            return Self::V1(state);
        }
        Self::V2(EpochStartSystemStateV2 {
            state,
            validator_pq_pubkeys,
            previous_pq_network_pubkeys: CommitteePqPublicKeys::default(),
        })
    }

    /// Adds the Network key that each validator had in `previous`, the state of the epoch before
    /// this one, if the validator uses another one now. Validators are matched by Sui address,
    /// because a validator can rotate its protocol key at the same epoch change. A validator that
    /// also rotates its `narwhal_network_pubkey` gets no previous key, so rotating both revokes
    /// the old post-quantum key at once.
    pub fn with_previous_pq_network_keys(self, previous: &Self) -> Self {
        let (mut state, previous) = match (self, previous) {
            (Self::V2(state), Self::V2(previous)) => (state, previous),
            (state, _) => return state,
        };
        if previous.epoch() + 1 != state.epoch() {
            return Self::V2(state);
        }
        let role = ValidatorPqPubkeyRole::Network;
        let previous_keys: HashMap<_, _> = previous
            .state
            .active_validators
            .iter()
            .filter_map(|validator| {
                let key = previous.get_pq_public_key(&validator.authority_name(), role)?;
                Some((
                    validator.sui_address,
                    (&validator.narwhal_network_pubkey, key),
                ))
            })
            .collect();
        let rotated: BTreeMap<_, _> = state
            .state
            .active_validators
            .iter()
            .filter_map(|validator| {
                let name = validator.authority_name();
                let key = state.get_pq_public_key(&name, role)?;
                let (network_pubkey, previous_key) = *previous_keys.get(&validator.sui_address)?;
                (*network_pubkey == validator.narwhal_network_pubkey && previous_key != key)
                    .then(|| ((name, role), previous_key.clone()))
            })
            .collect();
        state.previous_pq_network_pubkeys = rotated.into();
        Self::V2(state)
    }

    pub fn new_for_testing_with_epoch(epoch: EpochId) -> Self {
        Self::V1(EpochStartSystemStateV1::new_for_testing_with_epoch(epoch))
    }

    pub fn new_at_next_epoch_for_testing(&self) -> Self {
        match self {
            Self::V1(state) => Self::V1(state.new_at_next_epoch_for_testing()),
            Self::V2(state) => Self::V2(EpochStartSystemStateV2 {
                state: state.state.new_at_next_epoch_for_testing(),
                validator_pq_pubkeys: state.validator_pq_pubkeys.clone(),
                // No key changes, so the next epoch has no key that differs from this one.
                previous_pq_network_pubkeys: CommitteePqPublicKeys::default(),
            }),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Eq, PartialEq)]
pub struct EpochStartSystemStateV1 {
    epoch: EpochId,
    protocol_version: u64,
    reference_gas_price: u64,
    safe_mode: bool,
    epoch_start_timestamp_ms: u64,
    epoch_duration_ms: u64,
    active_validators: Vec<EpochStartValidatorInfoV1>,
}

impl EpochStartSystemStateV1 {
    pub fn new_for_testing() -> Self {
        Self::new_for_testing_with_epoch(0)
    }

    pub fn new_for_testing_with_epoch(epoch: EpochId) -> Self {
        Self {
            epoch,
            protocol_version: ProtocolVersion::MAX.as_u64(),
            reference_gas_price: crate::transaction::DEFAULT_VALIDATOR_GAS_PRICE,
            safe_mode: false,
            epoch_start_timestamp_ms: 0,
            epoch_duration_ms: 1000,
            active_validators: vec![],
        }
    }

    fn new_at_next_epoch_for_testing(&self) -> Self {
        Self {
            epoch: self.epoch + 1,
            protocol_version: self.protocol_version,
            reference_gas_price: self.reference_gas_price,
            safe_mode: self.safe_mode,
            epoch_start_timestamp_ms: self.epoch_start_timestamp_ms,
            epoch_duration_ms: self.epoch_duration_ms,
            active_validators: self.active_validators.clone(),
        }
    }
}

impl EpochStartSystemStateTrait for EpochStartSystemStateV1 {
    fn epoch(&self) -> EpochId {
        self.epoch
    }

    fn protocol_version(&self) -> ProtocolVersion {
        ProtocolVersion::new(self.protocol_version)
    }

    fn reference_gas_price(&self) -> u64 {
        self.reference_gas_price
    }

    fn safe_mode(&self) -> bool {
        self.safe_mode
    }

    fn epoch_start_timestamp_ms(&self) -> u64 {
        self.epoch_start_timestamp_ms
    }

    fn epoch_duration_ms(&self) -> u64 {
        self.epoch_duration_ms
    }

    fn get_validator_addresses(&self) -> Vec<SuiAddress> {
        self.active_validators
            .iter()
            .map(|validator| validator.sui_address)
            .collect()
    }

    fn get_sui_committee_with_network_metadata(&self) -> CommitteeWithNetworkMetadata {
        let validators = self
            .active_validators
            .iter()
            .map(|validator| {
                (
                    validator.authority_name(),
                    (
                        validator.voting_power,
                        NetworkMetadata {
                            network_address: validator.sui_net_address.clone(),
                            narwhal_primary_address: validator.narwhal_primary_address.clone(),
                            network_public_key: Some(validator.narwhal_network_pubkey.clone()),
                        },
                    ),
                )
            })
            .collect();

        CommitteeWithNetworkMetadata::new(self.epoch, validators)
    }

    fn get_sui_committee(&self) -> Committee {
        let voting_rights = self
            .active_validators
            .iter()
            .map(|validator| (validator.authority_name(), validator.voting_power))
            .collect();
        Committee::new(self.epoch, voting_rights)
    }

    fn get_consensus_committee(&self) -> ConsensusCommittee {
        let mut authorities = vec![];
        for validator in self.active_validators.iter() {
            authorities.push(Authority {
                stake: validator.voting_power as consensus_config::Stake,
                // TODO(mysticeti): Add EpochStartValidatorInfoV2 with new field for mysticeti address.
                address: validator.narwhal_primary_address.clone(),
                hostname: validator.hostname.clone(),
                authority_name: consensus_config::AuthorityName::from_bytes(
                    validator.protocol_pubkey.as_ref(),
                ),
                protocol_key: consensus_config::ProtocolPublicKey::new(
                    validator.narwhal_worker_pubkey.clone(),
                ),
                network_key: consensus_config::NetworkPublicKey::new(
                    validator.narwhal_network_pubkey.clone(),
                ),
                pq_protocol_key: None,
                pq_network_key: None,
            });
        }

        // Sort the authorities by their protocol (public) key in ascending order, same as the order
        // in the Sui committee returned from get_sui_committee().
        authorities.sort_by(|a1, a2| a1.authority_name.cmp(&a2.authority_name));

        for ((i, mysticeti_authority), sui_authority_name) in authorities
            .iter()
            .enumerate()
            .zip_debug_eq(self.get_sui_committee().names())
        {
            if sui_authority_name.0 != mysticeti_authority.authority_name.to_bytes() {
                error!(
                    "Mismatched authority order between Sui and Mysticeti! Index {}, Mysticeti authority {:?}\nSui authority name {}",
                    i, mysticeti_authority, sui_authority_name
                );
            }
        }

        ConsensusCommittee::new(self.epoch as consensus_config::Epoch, authorities)
    }

    fn get_consensus_committee_with_pq_block_keys(&self) -> ConsensusCommittee {
        self.get_consensus_committee()
    }

    fn add_pq_network_keys(
        &self,
        committee: ConsensusCommittee,
        _protocol_config: &ProtocolConfig,
    ) -> ConsensusCommittee {
        committee
    }

    fn get_validator_as_p2p_peers(
        &self,
        excluding_self: AuthorityName,
    ) -> Vec<(PeerId, Multiaddr)> {
        self.active_validators
            .iter()
            .filter(|validator| validator.authority_name() != excluding_self)
            .map(|validator| {
                let peer_id = PeerId(validator.narwhal_network_pubkey.0.to_bytes());
                (peer_id, validator.p2p_address.clone())
            })
            .collect()
    }

    fn get_authority_names_to_peer_ids(&self) -> HashMap<AuthorityName, PeerId> {
        self.active_validators
            .iter()
            .map(|validator| {
                let name = validator.authority_name();
                let peer_id = PeerId(validator.narwhal_network_pubkey.0.to_bytes());

                (name, peer_id)
            })
            .collect()
    }

    fn get_authority_names_to_hostnames(&self) -> HashMap<AuthorityName, String> {
        self.active_validators
            .iter()
            .map(|validator| {
                let name = validator.authority_name();
                let hostname = validator.hostname.clone();

                (name, hostname)
            })
            .collect()
    }

    fn get_pq_public_key(
        &self,
        _authority: &AuthorityName,
        _role: ValidatorPqPubkeyRole,
    ) -> Option<&ValidatorPqPublicKey> {
        None
    }

    fn has_unparsed_pq_public_key(
        &self,
        _authority: &AuthorityName,
        _role: ValidatorPqPubkeyRole,
    ) -> bool {
        false
    }

    fn get_previous_pq_network_key(
        &self,
        _authority: &AuthorityName,
    ) -> Option<&ValidatorPqPublicKey> {
        None
    }

    fn get_peer_ids_to_pq_network_keys(&self) -> Vec<(PeerId, ValidatorPqPublicKey)> {
        vec![]
    }
}

/// This state holds an `EpochStartSystemStateV1`, the post-quantum public keys of the committee,
/// and the post-quantum Network key that each validator that rotated it had in the previous epoch.
///
/// The keys are dynamic fields under the Sui system state object. The node reads them when it
/// builds this state, so that code that needs a key during the epoch does not read the store.
///
/// A key that this binary cannot parse stays in the state as bytes, and `get_pq_public_key`
/// does not return it.
#[derive(Serialize, Deserialize, Debug, Eq, PartialEq)]
pub struct EpochStartSystemStateV2 {
    state: EpochStartSystemStateV1,
    validator_pq_pubkeys: CommitteePqPublicKeys,
    /// By the name that the validator has in this epoch, with the Network role only. The epoch
    /// change removes a replaced key from the chain, so a node that restarts can only read it
    /// from here.
    previous_pq_network_pubkeys: CommitteePqPublicKeys,
}

impl EpochStartSystemStateTrait for EpochStartSystemStateV2 {
    fn epoch(&self) -> EpochId {
        self.state.epoch()
    }

    fn protocol_version(&self) -> ProtocolVersion {
        self.state.protocol_version()
    }

    fn reference_gas_price(&self) -> u64 {
        self.state.reference_gas_price()
    }

    fn safe_mode(&self) -> bool {
        self.state.safe_mode()
    }

    fn epoch_start_timestamp_ms(&self) -> u64 {
        self.state.epoch_start_timestamp_ms()
    }

    fn epoch_duration_ms(&self) -> u64 {
        self.state.epoch_duration_ms()
    }

    fn get_validator_addresses(&self) -> Vec<SuiAddress> {
        self.state.get_validator_addresses()
    }

    fn get_sui_committee(&self) -> Committee {
        self.state.get_sui_committee()
    }

    fn get_sui_committee_with_network_metadata(&self) -> CommitteeWithNetworkMetadata {
        self.state.get_sui_committee_with_network_metadata()
    }

    fn get_consensus_committee(&self) -> ConsensusCommittee {
        self.state.get_consensus_committee()
    }

    fn get_consensus_committee_with_pq_block_keys(&self) -> ConsensusCommittee {
        let mut keys = BTreeMap::new();
        for validator in &self.state.active_validators {
            let name = validator.authority_name();
            // Nodes that parse a Worker key differently would disagree on which signatures the
            // blocks of the validator must carry.
            if self
                .validator_pq_pubkeys
                .has_unparsed(&name, ValidatorPqPubkeyRole::Worker)
            {
                fatal!(
                    "Validator {name} has a Worker key on record that this binary cannot parse, \
                     so this node cannot verify the consensus blocks of that validator"
                );
            }
            let (ed25519, fndsa512) = match self
                .validator_pq_pubkeys
                .get(&name, ValidatorPqPubkeyRole::Worker)
            {
                None => continue,
                Some(ValidatorPqPublicKey::Ed25519FnDsa512(ed25519, fndsa512)) => {
                    (ed25519, fndsa512)
                }
                Some(ValidatorPqPublicKey::MLDSA44(_)) => {
                    warn!(
                        "Validator {name} has an ML-DSA-44 Worker key on record, which cannot \
                         sign consensus blocks, so its blocks carry the Ed25519 signature alone"
                    );
                    continue;
                }
            };
            // The Ed25519 half must be the worker key, which Move keeps unique among
            // validators. Otherwise two authorities could share one consensus key. A worker key
            // rotation leaves the old Worker key on record, and it is the way back to Ed25519
            // alone, so this is no error. A rotation back to the old worker key makes the old
            // Worker key apply again.
            if *ed25519 != validator.narwhal_worker_pubkey {
                info!(
                    "The Ed25519 half of the Worker key of validator {name} is not its worker \
                     key, so its consensus blocks carry the Ed25519 signature alone"
                );
                continue;
            }
            keys.insert(
                consensus_config::AuthorityName::from_bytes(validator.protocol_pubkey.as_ref()),
                consensus_config::PqProtocolPublicKey::new(fndsa512.clone()),
            );
        }
        self.get_consensus_committee().with_pq_protocol_keys(&keys)
    }

    fn add_pq_network_keys(
        &self,
        committee: ConsensusCommittee,
        protocol_config: &ProtocolConfig,
    ) -> ConsensusCommittee {
        if !protocol_config.consensus_pq_network_keys() {
            return committee;
        }
        let keys: BTreeMap<_, _> = self
            .state
            .active_validators
            .iter()
            .filter_map(|validator| {
                let key = self
                    .validator_pq_pubkeys
                    .get(&validator.authority_name(), ValidatorPqPubkeyRole::Network)?;
                let key = match key {
                    ValidatorPqPublicKey::MLDSA44(key) => {
                        PqNetworkPublicKey::MlDsa44(key.as_ref().to_vec())
                    }
                    ValidatorPqPublicKey::Ed25519FnDsa512(..) => return None,
                };
                Some((
                    consensus_config::NetworkPublicKey::new(
                        validator.narwhal_network_pubkey.clone(),
                    ),
                    key,
                ))
            })
            .collect();
        committee.with_pq_network_keys(&keys)
    }

    fn get_validator_as_p2p_peers(
        &self,
        excluding_self: AuthorityName,
    ) -> Vec<(PeerId, Multiaddr)> {
        self.state.get_validator_as_p2p_peers(excluding_self)
    }

    fn get_authority_names_to_peer_ids(&self) -> HashMap<AuthorityName, PeerId> {
        self.state.get_authority_names_to_peer_ids()
    }

    fn get_authority_names_to_hostnames(&self) -> HashMap<AuthorityName, String> {
        self.state.get_authority_names_to_hostnames()
    }

    fn get_pq_public_key(
        &self,
        authority: &AuthorityName,
        role: ValidatorPqPubkeyRole,
    ) -> Option<&ValidatorPqPublicKey> {
        self.validator_pq_pubkeys.get(authority, role)
    }

    fn has_unparsed_pq_public_key(
        &self,
        authority: &AuthorityName,
        role: ValidatorPqPubkeyRole,
    ) -> bool {
        self.validator_pq_pubkeys.has_unparsed(authority, role)
    }

    fn get_previous_pq_network_key(
        &self,
        authority: &AuthorityName,
    ) -> Option<&ValidatorPqPublicKey> {
        self.previous_pq_network_pubkeys
            .get(authority, ValidatorPqPubkeyRole::Network)
    }

    fn get_peer_ids_to_pq_network_keys(&self) -> Vec<(PeerId, ValidatorPqPublicKey)> {
        let network = ValidatorPqPubkeyRole::Network;
        [
            &self.validator_pq_pubkeys,
            &self.previous_pq_network_pubkeys,
        ]
        .into_iter()
        .flat_map(|keys| {
            self.state
                .active_validators
                .iter()
                .filter_map(move |validator| {
                    let key = keys.get(&validator.authority_name(), network)?;
                    let peer_id = PeerId(validator.narwhal_network_pubkey.0.to_bytes());
                    Some((peer_id, key.clone()))
                })
        })
        .collect()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct EpochStartValidatorInfoV1 {
    pub sui_address: SuiAddress,
    pub protocol_pubkey: AuthorityPublicKey,
    pub narwhal_network_pubkey: NetworkPublicKey,
    pub narwhal_worker_pubkey: NetworkPublicKey,
    pub sui_net_address: Multiaddr,
    pub p2p_address: Multiaddr,
    pub narwhal_primary_address: Multiaddr,
    pub narwhal_worker_address: Multiaddr,
    pub voting_power: StakeUnit,
    pub hostname: String,
}

impl EpochStartValidatorInfoV1 {
    pub fn authority_name(&self) -> AuthorityName {
        (&self.protocol_pubkey).into()
    }
}

#[cfg(test)]
mod test {
    use crate::base_types::{AuthorityName, SuiAddress};
    use crate::committee::CommitteeTrait;
    use crate::crypto::{
        AuthorityKeyPair, NetworkKeyPair, NetworkPublicKey, VALIDATOR_MLDSA44_FLAG, get_key_pair,
    };
    use crate::sui_system_state::epoch_start_sui_system_state::{
        EpochStartSystemState, EpochStartSystemStateTrait, EpochStartSystemStateV1,
        EpochStartValidatorInfoV1,
    };
    use crate::sui_system_state::validator_pq_pubkey::{
        CommitteePqPublicKeys, ValidatorPqPubkeyRole, ValidatorPqPublicKey,
    };
    use consensus_config::PqNetworkPublicKey;
    use fastcrypto::encoding::{Base64, Encoding};
    use fastcrypto::hash::{Blake2b256, HashFunction};
    use fastcrypto::traits::{KeyPair, ToFromBytes};
    use fastcrypto_pq::fndsa512::FNDSA512KeyPair;
    use fastcrypto_pq::mldsa44::MLDSA44KeyPair;
    use mysten_common::ZipDebugEqIteratorExt;
    use mysten_network::Multiaddr;
    use rand::thread_rng;
    use rand::{SeedableRng, rngs::StdRng};
    use std::collections::BTreeMap;
    use sui_protocol_config::{ProtocolConfig, ProtocolVersion};

    fn validator_info(index: usize) -> EpochStartValidatorInfoV1 {
        let (sui_address, protocol_key): (SuiAddress, AuthorityKeyPair) = get_key_pair();
        let network_key = NetworkKeyPair::generate(&mut thread_rng());
        let worker_key = NetworkKeyPair::generate(&mut thread_rng());
        EpochStartValidatorInfoV1 {
            sui_address,
            protocol_pubkey: protocol_key.public().clone(),
            narwhal_network_pubkey: network_key.public().clone(),
            narwhal_worker_pubkey: worker_key.public().clone(),
            sui_net_address: Multiaddr::empty(),
            p2p_address: Multiaddr::empty(),
            narwhal_primary_address: Multiaddr::empty(),
            narwhal_worker_address: Multiaddr::empty(),
            voting_power: 2_500,
            hostname: format!("host-{index}"),
        }
    }

    // A node reads the state that it stored before it was upgraded.
    #[test]
    fn test_stored_v1_state_deserializes() {
        let mut bytes = vec![0];
        for value in [7u64, 147, 1_000] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.push(1);
        for value in [42u64, 86_400_000] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.push(0);

        let state: EpochStartSystemState = bcs::from_bytes(&bytes).unwrap();
        assert_eq!(
            state,
            EpochStartSystemState::new_v1(7, 147, 1_000, true, 42, 86_400_000, vec![])
        );

        let validators: Vec<_> = (0..4).map(validator_info).collect();
        let state = EpochStartSystemState::new_v1(7, 147, 1_000, false, 42, 1, validators);
        let EpochStartSystemState::V1(inner) = &state else {
            unreachable!()
        };
        let bytes = [vec![0], bcs::to_bytes(inner).unwrap()].concat();
        assert_eq!(bcs::to_bytes(&state).unwrap(), bytes);
        assert_eq!(
            bcs::from_bytes::<EpochStartSystemState>(&bytes).unwrap(),
            state
        );
    }

    // A later binary can store a key of a scheme or for a role that this binary does not know.
    // The state still deserializes. It keeps those entries as bytes and writes them back.
    #[test]
    fn test_stored_v2_state_keeps_unknown_pq_public_keys() {
        let validators: Vec<_> = (0..4).map(validator_info).collect();
        let authorities: Vec<_> = validators.iter().map(|v| v.authority_name()).collect();
        let v1 = EpochStartSystemState::new_v1(7, 147, 1_000, false, 42, 1, validators);
        let EpochStartSystemState::V1(inner) = &v1 else {
            unreachable!()
        };
        let inner_bytes = bcs::to_bytes(inner).unwrap();
        let keypair = MLDSA44KeyPair::generate(&mut thread_rng());
        let pubkey_bytes = [&[VALIDATOR_MLDSA44_FLAG], keypair.public().as_ref()].concat();
        let unknown_scheme = [&[0xff], keypair.public().as_ref()].concat();
        let network = ValidatorPqPubkeyRole::Network as u8;
        let worker = ValidatorPqPubkeyRole::Worker as u8;
        let unknown_role = 9u8;
        let stored = BTreeMap::from([
            ((authorities[0], network), pubkey_bytes.clone()),
            ((authorities[0], worker), unknown_scheme.clone()),
            ((authorities[1], unknown_role), pubkey_bytes.clone()),
            ((authorities[2], worker), pubkey_bytes.clone()),
        ]);
        let bytes = [
            vec![1],
            inner_bytes.clone(),
            bcs::to_bytes(&stored).unwrap(),
            // No key of the previous epoch.
            vec![0],
        ]
        .concat();

        let state: EpochStartSystemState = bcs::from_bytes(&bytes).unwrap();
        let pubkey = ValidatorPqPublicKey::from_bytes(&pubkey_bytes).unwrap();
        let expected = v1.with_validator_pq_pubkeys(CommitteePqPublicKeys::new(
            BTreeMap::from([
                (
                    (authorities[0], ValidatorPqPubkeyRole::Network),
                    pubkey.clone(),
                ),
                ((authorities[2], ValidatorPqPubkeyRole::Worker), pubkey),
            ]),
            BTreeMap::from([
                ((authorities[0], worker), unknown_scheme),
                ((authorities[1], unknown_role), pubkey_bytes),
            ]),
        ));
        assert_eq!(state, expected);
        assert_eq!(
            state.get_pq_public_key(&authorities[0], ValidatorPqPubkeyRole::Worker),
            None
        );
        let EpochStartSystemState::V2(v2) = &state else {
            unreachable!()
        };
        assert!(
            v2.validator_pq_pubkeys
                .has_unparsed(&authorities[0], ValidatorPqPubkeyRole::Worker)
        );
        assert!(
            !v2.validator_pq_pubkeys
                .has_unparsed(&authorities[2], ValidatorPqPubkeyRole::Worker)
        );

        // The state writes back the bytes that it read.
        assert_eq!(bcs::to_bytes(&state).unwrap(), bytes);

        // Malformed framing is still an error.
        assert!(bcs::from_bytes::<EpochStartSystemState>(&bytes[..bytes.len() - 1]).is_err());
    }

    // Consensus takes each validator's Network key on record as its post-quantum TLS key, and
    // no other role's key.
    #[test]
    fn test_consensus_committee_has_network_pq_keys() {
        let validators: Vec<_> = (0..4).map(validator_info).collect();
        let authorities: Vec<_> = validators.iter().map(|v| v.authority_name()).collect();
        let v1 = || EpochStartSystemState::new_v1(7, 147, 1_000, false, 42, 1, validators.clone());
        let keypair = || MLDSA44KeyPair::generate(&mut thread_rng());
        let (first, second, worker) = (keypair(), keypair(), keypair());
        let pubkey =
            |keypair: &MLDSA44KeyPair| ValidatorPqPublicKey::MLDSA44(keypair.public().clone());
        let state = v1().with_validator_pq_pubkeys(
            BTreeMap::from([
                (
                    (authorities[0], ValidatorPqPubkeyRole::Network),
                    pubkey(&first),
                ),
                (
                    (authorities[0], ValidatorPqPubkeyRole::Worker),
                    pubkey(&worker),
                ),
                (
                    (authorities[2], ValidatorPqPubkeyRole::Network),
                    pubkey(&second),
                ),
                (
                    (authorities[3], ValidatorPqPubkeyRole::Worker),
                    pubkey(&worker),
                ),
                (
                    (authorities[3], ValidatorPqPubkeyRole::Protocol),
                    pubkey(&worker),
                ),
            ])
            .into(),
        );

        let mut protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();
        protocol_config.set_consensus_pq_network_keys_for_testing(true);
        let committee = state.get_consensus_committee_with_pq_network_keys(&protocol_config);
        let expected = |name| {
            if name == authorities[0] {
                Some(PqNetworkPublicKey::MlDsa44(
                    first.public().as_ref().to_vec(),
                ))
            } else if name == authorities[2] {
                Some(PqNetworkPublicKey::MlDsa44(
                    second.public().as_ref().to_vec(),
                ))
            } else {
                None
            }
        };
        for (_, authority) in committee.authorities() {
            let name = AuthorityName::from_bytes(authority.authority_name.to_bytes()).unwrap();
            assert_eq!(authority.pq_network_key, expected(name), "{name}");
        }
        // The record holds the raw public key, without the scheme flag of the on-chain encoding.
        assert_eq!(first.public().as_ref().len(), 1_312);
        // The node logs a record as the digest that `sui validator` prints for the key.
        let record = expected(authorities[0]).unwrap();
        assert_eq!(
            format!("{record:?}"),
            format!(
                "MlDsa44(blake2b256 {})",
                Base64::encode(Blake2b256::digest(
                    ValidatorPqPublicKey::MLDSA44(first.public().clone()).to_bytes()
                ))
            )
        );

        // Everything else matches the committee of the state without keys.
        let without_keys = committee.with_pq_network_keys(&BTreeMap::new());
        assert_eq!(
            format!("{without_keys:?}"),
            format!("{:?}", v1().get_consensus_committee())
        );
        for (_, authority) in v1()
            .get_consensus_committee_with_pq_network_keys(&protocol_config)
            .authorities()
        {
            assert_eq!(authority.pq_network_key, None);
        }

        // Without the flag, and in the committee for other uses, no authority has a record.
        protocol_config.set_consensus_pq_network_keys_for_testing(false);
        for committee in [
            state.get_consensus_committee_with_pq_network_keys(&protocol_config),
            state.get_consensus_committee(),
        ] {
            for (_, authority) in committee.authorities() {
                assert_eq!(authority.pq_network_key, None);
            }
        }
    }

    #[test]
    fn test_v2_state_holds_pq_public_keys() {
        let validators: Vec<_> = (0..4).map(validator_info).collect();
        let authorities: Vec<_> = validators.iter().map(|v| v.authority_name()).collect();
        let v1 = || EpochStartSystemState::new_v1(7, 147, 1_000, false, 42, 1, validators.clone());
        let network = ValidatorPqPubkeyRole::Network;
        let worker = ValidatorPqPubkeyRole::Worker;
        let pubkey = || {
            let keypair = MLDSA44KeyPair::generate(&mut thread_rng());
            let bytes = [&[VALIDATOR_MLDSA44_FLAG], keypair.public().as_ref()].concat();
            ValidatorPqPublicKey::from_bytes(&bytes).unwrap()
        };
        let pubkeys = BTreeMap::from([
            ((authorities[0], network), pubkey()),
            ((authorities[0], worker), pubkey()),
            ((authorities[2], network), pubkey()),
            ((authorities[3], worker), pubkey()),
        ]);

        let state = v1().with_validator_pq_pubkeys(pubkeys.clone().into());
        assert!(matches!(state, EpochStartSystemState::V2(_)));
        // A state without keys is stored as `V1`.
        assert_eq!(
            v1().with_validator_pq_pubkeys(CommitteePqPublicKeys::default()),
            v1()
        );
        let without_keys = v1()
            .with_validator_pq_pubkeys(pubkeys.clone().into())
            .with_validator_pq_pubkeys(CommitteePqPublicKeys::default());
        assert_eq!(without_keys, v1());
        for authority in &authorities {
            for role in ValidatorPqPubkeyRole::ALL {
                assert_eq!(
                    state.get_pq_public_key(authority, role),
                    pubkeys.get(&(*authority, role))
                );
                assert_eq!(v1().get_pq_public_key(authority, role), None);
            }
        }
        assert_eq!(state.get_sui_committee(), v1().get_sui_committee());
        assert_eq!(state.epoch(), 7);

        // Only validators with a Network key are listed, with that key and not the Worker key.
        let peer_ids = state.get_authority_names_to_peer_ids();
        assert_eq!(
            state.get_peer_ids_to_pq_network_keys(),
            [authorities[0], authorities[2]]
                .map(|authority| (peer_ids[&authority], pubkeys[&(authority, network)].clone()))
        );
        assert_eq!(v1().get_peer_ids_to_pq_network_keys(), vec![]);

        let bytes = bcs::to_bytes(&state).unwrap();
        assert_eq!(bytes[0], 1);
        assert_eq!(
            bcs::from_bytes::<EpochStartSystemState>(&bytes).unwrap(),
            state
        );

        let next = state.new_at_next_epoch_for_testing();
        assert_eq!(next.epoch(), 8);
        assert_eq!(
            next.get_pq_public_key(&authorities[2], network),
            pubkeys.get(&(authorities[2], network))
        );

        // The node logs the state, and a public key is about 1.3 KB.
        assert!(format!("{state:?}").len() < format!("{:?}", v1()).len() + 1_000);
    }

    #[test]
    fn test_v2_state_holds_the_network_keys_of_the_previous_epoch() {
        let mut validators: Vec<_> = (0..4).map(validator_info).collect();
        let names = |validators: &[EpochStartValidatorInfoV1]| -> Vec<_> {
            validators.iter().map(|v| v.authority_name()).collect()
        };
        let network = ValidatorPqPubkeyRole::Network;
        let pubkey = || {
            let keypair = MLDSA44KeyPair::generate(&mut thread_rng());
            ValidatorPqPublicKey::MLDSA44(keypair.public().clone())
        };
        let state = |epoch, validators: &[EpochStartValidatorInfoV1], keys: BTreeMap<_, _>| {
            EpochStartSystemState::new_v1(epoch, 147, 1_000, false, 42, 1, validators.to_vec())
                .with_validator_pq_pubkeys(keys.into())
        };
        let (old, kept, replaced, new, first) = (pubkey(), pubkey(), pubkey(), pubkey(), pubkey());

        let old_names = names(&validators);
        let previous = state(
            7,
            &validators,
            BTreeMap::from([
                ((old_names[0], network), old.clone()),
                ((old_names[1], network), kept.clone()),
                ((old_names[2], network), pubkey()),
            ]),
        );
        // Validator 0 rotates every key but its Ed25519 network key, and the order of the
        // validators changes.
        validators[0] = EpochStartValidatorInfoV1 {
            sui_address: validators[0].sui_address,
            narwhal_network_pubkey: validators[0].narwhal_network_pubkey.clone(),
            ..validator_info(0)
        };
        validators.reverse();
        let current_names = names(&validators);
        let (rotated, unchanged, without_key, registered) = (
            current_names[3],
            current_names[2],
            current_names[1],
            current_names[0],
        );
        let keys = BTreeMap::from([
            ((rotated, network), new.clone()),
            ((unchanged, network), kept.clone()),
            ((registered, network), first.clone()),
        ]);

        let current = state(8, &validators, keys.clone()).with_previous_pq_network_keys(&previous);
        assert_eq!(current.get_previous_pq_network_key(&rotated), Some(&old));
        for name in [unchanged, without_key, registered] {
            assert_eq!(current.get_previous_pq_network_key(&name), None);
        }
        assert_eq!(current.get_pq_public_key(&rotated, network), Some(&new));
        let peer_ids = current.get_authority_names_to_peer_ids();
        assert_eq!(
            current.get_peer_ids_to_pq_network_keys(),
            vec![
                (peer_ids[&registered], first),
                (peer_ids[&unchanged], kept),
                (peer_ids[&rotated], new),
                (peer_ids[&rotated], old),
            ]
        );
        let bytes = bcs::to_bytes(&current).unwrap();
        assert_eq!(bytes[0], 1);
        assert_eq!(
            bcs::from_bytes::<EpochStartSystemState>(&bytes).unwrap(),
            current
        );

        // A validator that rotates its Ed25519 network key too gets no previous key.
        let mut revoked = validators.clone();
        revoked[3].narwhal_network_pubkey = validator_info(0).narwhal_network_pubkey;
        assert_eq!(
            state(8, &revoked, keys.clone()).with_previous_pq_network_keys(&previous),
            state(8, &revoked, keys.clone())
        );

        // The previous key lasts for one epoch.
        let next = state(9, &validators, keys.clone()).with_previous_pq_network_keys(&current);
        assert_eq!(next, state(9, &validators, keys.clone()));
        // Rotations in two epochs in a row.
        let mut next_keys = keys.clone();
        next_keys.insert((rotated, network), pubkey());
        let next = state(9, &validators, next_keys).with_previous_pq_network_keys(&current);
        assert_eq!(
            next.get_previous_pq_network_key(&rotated),
            keys.get(&(rotated, network))
        );
        // A key of an epoch that is not the one before is not used.
        let mut other_keys = keys.clone();
        other_keys.insert((rotated, network), replaced);
        assert_eq!(
            state(10, &validators, other_keys.clone()).with_previous_pq_network_keys(&current),
            state(10, &validators, other_keys)
        );
        // A state without keys, before or after, gives no previous key.
        assert_eq!(
            state(9, &validators, BTreeMap::new()).with_previous_pq_network_keys(&current),
            state(9, &validators, BTreeMap::new())
        );
        assert_eq!(
            state(8, &validators, keys.clone()).with_previous_pq_network_keys(&state(
                7,
                &validators,
                BTreeMap::new()
            )),
            state(8, &validators, keys)
        );
    }

    // Only an Ed25519 + FN-DSA-512 Worker key whose Ed25519 half is the worker key of its
    // validator gives that validator an FN-DSA-512 block key. No protocol key changes.
    #[test]
    fn test_consensus_committee_with_pq_block_keys() {
        let validators: Vec<_> = (0..4).map(validator_info).collect();
        let authorities: Vec<_> = validators.iter().map(|v| v.authority_name()).collect();
        let mut rng = StdRng::from_seed([3; 32]);
        let fndsa512_key = FNDSA512KeyPair::generate(&mut rng);
        let double_key = |worker_key: &NetworkPublicKey| {
            ValidatorPqPublicKey::Ed25519FnDsa512(worker_key.clone(), fndsa512_key.public().clone())
        };
        let other_worker_key = NetworkKeyPair::generate(&mut rng).public().clone();
        let mldsa44_key = MLDSA44KeyPair::generate(&mut rng);
        let mldsa44_pubkey = ValidatorPqPublicKey::from_bytes(
            &[&[VALIDATOR_MLDSA44_FLAG], mldsa44_key.public().as_ref()].concat(),
        )
        .unwrap();
        let worker = ValidatorPqPubkeyRole::Worker;
        let pubkeys = BTreeMap::from([
            ((authorities[0], worker), double_key(&other_worker_key)),
            (
                (authorities[1], worker),
                double_key(&validators[1].narwhal_worker_pubkey),
            ),
            ((authorities[2], worker), mldsa44_pubkey),
            (
                (authorities[3], ValidatorPqPubkeyRole::Network),
                double_key(&validators[3].narwhal_worker_pubkey),
            ),
        ]);
        let v1 = EpochStartSystemState::new_v1(7, 147, 1_000, false, 42, 1, validators);
        let state = v1
            .new_at_next_epoch_for_testing()
            .with_validator_pq_pubkeys(pubkeys.into());

        let plain = state.get_consensus_committee();
        let with_keys = state.get_consensus_committee_with_pq_block_keys();
        assert_eq!(
            format!("{:?}", v1.get_consensus_committee_with_pq_block_keys()),
            format!("{:?}", v1.get_consensus_committee())
        );
        for ((_, plain), (_, with_keys)) in
            plain.authorities().zip_debug_eq(with_keys.authorities())
        {
            assert_eq!(plain.authority_name, with_keys.authority_name);
            assert_eq!(with_keys.protocol_key, plain.protocol_key);
            assert!(plain.pq_protocol_key.is_none());
            let name = AuthorityName::from_bytes(plain.authority_name.to_bytes()).unwrap();
            let expected = (name == authorities[1])
                .then(|| consensus_config::PqProtocolPublicKey::new(fndsa512_key.public().clone()));
            assert_eq!(with_keys.pq_protocol_key, expected);
        }
    }

    // A node that cannot parse a Worker key on record cannot tell which signatures the blocks
    // of that validator must carry, so it stops.
    #[test]
    #[should_panic(expected = "has a Worker key on record that this binary cannot parse")]
    fn test_consensus_committee_with_unparsed_worker_key_stops() {
        let validators: Vec<_> = (0..4).map(validator_info).collect();
        let authority = validators[0].authority_name();
        let state = EpochStartSystemState::new_v1(7, 147, 1_000, false, 42, 1, validators)
            .with_validator_pq_pubkeys(CommitteePqPublicKeys::new(
                BTreeMap::new(),
                BTreeMap::from([(
                    (authority, ValidatorPqPubkeyRole::Worker as u8),
                    vec![0xff; 100],
                )]),
            ));
        state.get_consensus_committee_with_pq_block_keys();
    }

    #[test]
    fn test_sui_and_mysticeti_committee_are_same() {
        // GIVEN
        let mut active_validators = vec![];

        for i in 0..10 {
            let (sui_address, protocol_key): (SuiAddress, AuthorityKeyPair) = get_key_pair();
            let narwhal_network_key = NetworkKeyPair::generate(&mut thread_rng());

            active_validators.push(EpochStartValidatorInfoV1 {
                sui_address,
                protocol_pubkey: protocol_key.public().clone(),
                narwhal_network_pubkey: narwhal_network_key.public().clone(),
                narwhal_worker_pubkey: narwhal_network_key.public().clone(),
                sui_net_address: Multiaddr::empty(),
                p2p_address: Multiaddr::empty(),
                narwhal_primary_address: Multiaddr::empty(),
                narwhal_worker_address: Multiaddr::empty(),
                voting_power: 1_000,
                hostname: format!("host-{i}").to_string(),
            })
        }

        let state = EpochStartSystemStateV1 {
            epoch: 10,
            protocol_version: ProtocolVersion::MAX.as_u64(),
            reference_gas_price: 0,
            safe_mode: false,
            epoch_start_timestamp_ms: 0,
            epoch_duration_ms: 0,
            active_validators,
        };

        // WHEN
        let sui_committee = state.get_sui_committee();
        let consensus_committee = state.get_consensus_committee();

        // THEN
        // assert the validators details
        assert_eq!(sui_committee.num_members(), 10);
        assert_eq!(sui_committee.num_members(), consensus_committee.size());
        assert_eq!(
            sui_committee.validity_threshold(),
            consensus_committee.validity_threshold()
        );
        assert_eq!(
            sui_committee.quorum_threshold(),
            consensus_committee.quorum_threshold()
        );
        assert_eq!(state.epoch, consensus_committee.epoch());

        for (authority_index, consensus_authority) in consensus_committee.authorities() {
            let sui_authority_name = sui_committee
                .authority_by_index(authority_index.value() as u32)
                .unwrap();

            assert_eq!(
                consensus_authority.authority_name.to_bytes(),
                sui_authority_name.0,
                "Mysten & SUI committee member of same index correspond to different public key"
            );
            assert_eq!(
                consensus_authority.stake,
                sui_committee.weight(sui_authority_name),
                "Mysten & SUI committee member stake differs"
            );
        }
    }
}
