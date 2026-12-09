// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use enum_dispatch::enum_dispatch;
use std::collections::HashMap;
use std::fmt;

use crate::base_types::{AuthorityName, EpochId, SuiAddress};
use crate::committee::{Committee, CommitteeWithNetworkMetadata, NetworkMetadata, StakeUnit};
use crate::crypto::{AuthorityPublicKey, NetworkPublicKey};
use crate::multiaddr::Multiaddr;
use crate::sui_system_state::validator_pq_pubkey::{ValidatorPqPubkeyRole, ValidatorPqPublicKey};
use anemo::PeerId;
use consensus_config::{Authority, Committee as ConsensusCommittee};
use mysten_common::ZipDebugEqIteratorExt;
use serde::{Deserialize, Serialize};
use sui_protocol_config::ProtocolVersion;
use tracing::{error, warn};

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
    fn get_validator_as_p2p_peers(&self, excluding_self: AuthorityName)
    -> Vec<(PeerId, Multiaddr)>;
    fn get_authority_names_to_peer_ids(&self) -> HashMap<AuthorityName, PeerId>;
    fn get_authority_names_to_hostnames(&self) -> HashMap<AuthorityName, String>;
    /// Returns the post-quantum public keys that the active validators use for `role` in this
    /// epoch.
    /// A validator without a key for `role`, or with a key of a scheme that this binary does not
    /// support, has no entry.
    fn get_authority_names_to_pq_public_keys(
        &self,
        role: ValidatorPqPubkeyRole,
    ) -> HashMap<AuthorityName, ValidatorPqPublicKey>;
    /// Returns the post-quantum network (TLS) public keys of the active validators, keyed by the
    /// peer ID that their Ed25519 network key gives them.
    fn get_peer_ids_to_pq_network_public_keys(&self) -> HashMap<PeerId, ValidatorPqPublicKey>;
}

/// This type captures the minimum amount of information from SuiSystemState needed by a validator
/// to run the protocol. This allows us to decouple from the actual SuiSystemState type, and hence
/// do not need to evolve it when we upgrade the SuiSystemState type.
/// Evolving EpochStartSystemState is also a lot easier in that we could add optional fields
/// and fill them with None for older versions. When we absolutely must delete fields, we could
/// also add new db tables to store the new version. This is OK because we only store one copy of
/// this as part of EpochStartConfiguration for the most recent epoch in the db.
#[derive(Serialize, Deserialize, Debug, Eq, PartialEq)]
#[enum_dispatch(EpochStartSystemStateTrait)]
pub enum EpochStartSystemState {
    V1(EpochStartSystemStateV1),
    /// V2 adds the post-quantum public keys of the active validators to V1. It is built only when at
    /// least one active validator has a post-quantum key, so a node writes V1 to its database
    /// until validators register keys, and an older binary can still read that database.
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

    /// Adds the post-quantum public keys of the active validators. `pq_pubkeys` returns the keys
    /// of the validator with the given address. Returns V1 unchanged when no validator has a key.
    pub fn with_pq_pubkeys(
        self,
        mut pq_pubkeys: impl FnMut(SuiAddress) -> EpochStartValidatorPqPubkeysV1,
    ) -> Self {
        let state = match self {
            Self::V1(state) => state,
            Self::V2(state) => state.into_v1(),
        };
        let active_validators: Vec<EpochStartValidatorInfoV2> = state
            .active_validators
            .into_iter()
            .map(|info| {
                let pq_pubkeys = pq_pubkeys(info.sui_address);
                EpochStartValidatorInfoV2 { info, pq_pubkeys }
            })
            .collect();
        let v2 = EpochStartSystemStateV2 {
            epoch: state.epoch,
            protocol_version: state.protocol_version,
            reference_gas_price: state.reference_gas_price,
            safe_mode: state.safe_mode,
            epoch_start_timestamp_ms: state.epoch_start_timestamp_ms,
            epoch_duration_ms: state.epoch_duration_ms,
            active_validators,
        };
        if v2
            .active_validators
            .iter()
            .all(|validator| validator.pq_pubkeys.is_empty())
        {
            Self::V1(v2.into_v1())
        } else {
            Self::V2(v2)
        }
    }

    pub fn new_for_testing_with_epoch(epoch: EpochId) -> Self {
        Self::V1(EpochStartSystemStateV1::new_for_testing_with_epoch(epoch))
    }

    pub fn new_at_next_epoch_for_testing(&self) -> Self {
        match self {
            Self::V1(state) => Self::V1(EpochStartSystemStateV1 {
                epoch: state.epoch + 1,
                protocol_version: state.protocol_version,
                reference_gas_price: state.reference_gas_price,
                safe_mode: state.safe_mode,
                epoch_start_timestamp_ms: state.epoch_start_timestamp_ms,
                epoch_duration_ms: state.epoch_duration_ms,
                active_validators: state.active_validators.clone(),
            }),
            Self::V2(state) => Self::V2(EpochStartSystemStateV2 {
                epoch: state.epoch + 1,
                protocol_version: state.protocol_version,
                reference_gas_price: state.reference_gas_price,
                safe_mode: state.safe_mode,
                epoch_start_timestamp_ms: state.epoch_start_timestamp_ms,
                epoch_duration_ms: state.epoch_duration_ms,
                active_validators: state.active_validators.clone(),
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
        validator_addresses(&self.active_validators)
    }

    fn get_sui_committee_with_network_metadata(&self) -> CommitteeWithNetworkMetadata {
        sui_committee_with_network_metadata(self.epoch, &self.active_validators)
    }

    fn get_sui_committee(&self) -> Committee {
        sui_committee(self.epoch, &self.active_validators)
    }

    fn get_consensus_committee(&self) -> ConsensusCommittee {
        consensus_committee(self.epoch, &self.active_validators)
    }

    fn get_validator_as_p2p_peers(
        &self,
        excluding_self: AuthorityName,
    ) -> Vec<(PeerId, Multiaddr)> {
        validator_as_p2p_peers(&self.active_validators, excluding_self)
    }

    fn get_authority_names_to_peer_ids(&self) -> HashMap<AuthorityName, PeerId> {
        authority_names_to_peer_ids(&self.active_validators)
    }

    fn get_authority_names_to_hostnames(&self) -> HashMap<AuthorityName, String> {
        authority_names_to_hostnames(&self.active_validators)
    }

    fn get_authority_names_to_pq_public_keys(
        &self,
        _role: ValidatorPqPubkeyRole,
    ) -> HashMap<AuthorityName, ValidatorPqPublicKey> {
        HashMap::new()
    }

    fn get_peer_ids_to_pq_network_public_keys(&self) -> HashMap<PeerId, ValidatorPqPublicKey> {
        HashMap::new()
    }
}

#[derive(Serialize, Deserialize, Debug, Eq, PartialEq)]
pub struct EpochStartSystemStateV2 {
    epoch: EpochId,
    protocol_version: u64,
    reference_gas_price: u64,
    safe_mode: bool,
    epoch_start_timestamp_ms: u64,
    epoch_duration_ms: u64,
    active_validators: Vec<EpochStartValidatorInfoV2>,
}

impl EpochStartSystemStateV2 {
    fn into_v1(self) -> EpochStartSystemStateV1 {
        EpochStartSystemStateV1 {
            epoch: self.epoch,
            protocol_version: self.protocol_version,
            reference_gas_price: self.reference_gas_price,
            safe_mode: self.safe_mode,
            epoch_start_timestamp_ms: self.epoch_start_timestamp_ms,
            epoch_duration_ms: self.epoch_duration_ms,
            active_validators: self
                .active_validators
                .into_iter()
                .map(|validator| validator.info)
                .collect(),
        }
    }

    fn validator_infos(&self) -> impl Iterator<Item = &EpochStartValidatorInfoV1> + Clone {
        self.active_validators
            .iter()
            .map(|validator| &validator.info)
    }
}

impl EpochStartSystemStateTrait for EpochStartSystemStateV2 {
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
        validator_addresses(self.validator_infos())
    }

    fn get_sui_committee_with_network_metadata(&self) -> CommitteeWithNetworkMetadata {
        sui_committee_with_network_metadata(self.epoch, self.validator_infos())
    }

    fn get_sui_committee(&self) -> Committee {
        sui_committee(self.epoch, self.validator_infos())
    }

    fn get_consensus_committee(&self) -> ConsensusCommittee {
        consensus_committee(self.epoch, self.validator_infos())
    }

    fn get_validator_as_p2p_peers(
        &self,
        excluding_self: AuthorityName,
    ) -> Vec<(PeerId, Multiaddr)> {
        validator_as_p2p_peers(self.validator_infos(), excluding_self)
    }

    fn get_authority_names_to_peer_ids(&self) -> HashMap<AuthorityName, PeerId> {
        authority_names_to_peer_ids(self.validator_infos())
    }

    fn get_authority_names_to_hostnames(&self) -> HashMap<AuthorityName, String> {
        authority_names_to_hostnames(self.validator_infos())
    }

    fn get_authority_names_to_pq_public_keys(
        &self,
        role: ValidatorPqPubkeyRole,
    ) -> HashMap<AuthorityName, ValidatorPqPublicKey> {
        self.active_validators
            .iter()
            .filter_map(|validator| {
                let pubkey = validator.pq_public_key(role)?;
                Some((validator.info.authority_name(), pubkey))
            })
            .collect()
    }

    fn get_peer_ids_to_pq_network_public_keys(&self) -> HashMap<PeerId, ValidatorPqPublicKey> {
        self.active_validators
            .iter()
            .filter_map(|validator| {
                let pubkey = validator.pq_public_key(ValidatorPqPubkeyRole::Network)?;
                Some((validator.info.peer_id(), pubkey))
            })
            .collect()
    }
}

fn validator_addresses<'a>(
    validators: impl IntoIterator<Item = &'a EpochStartValidatorInfoV1>,
) -> Vec<SuiAddress> {
    validators
        .into_iter()
        .map(|validator| validator.sui_address)
        .collect()
}

fn sui_committee_with_network_metadata<'a>(
    epoch: EpochId,
    validators: impl IntoIterator<Item = &'a EpochStartValidatorInfoV1>,
) -> CommitteeWithNetworkMetadata {
    let validators = validators
        .into_iter()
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

    CommitteeWithNetworkMetadata::new(epoch, validators)
}

fn sui_committee<'a>(
    epoch: EpochId,
    validators: impl IntoIterator<Item = &'a EpochStartValidatorInfoV1>,
) -> Committee {
    let voting_rights = validators
        .into_iter()
        .map(|validator| (validator.authority_name(), validator.voting_power))
        .collect();
    Committee::new(epoch, voting_rights)
}

fn consensus_committee<'a>(
    epoch: EpochId,
    validators: impl IntoIterator<Item = &'a EpochStartValidatorInfoV1> + Clone,
) -> ConsensusCommittee {
    let mut authorities = vec![];
    for validator in validators.clone() {
        authorities.push(Authority {
            stake: validator.voting_power as consensus_config::Stake,
            // TODO(mysticeti): Add a validator info version with a field for the mysticeti address.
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
        });
    }

    // Sort the authorities by their protocol (public) key in ascending order, same as the order
    // in the Sui committee returned from get_sui_committee().
    authorities.sort_by(|a1, a2| a1.authority_name.cmp(&a2.authority_name));

    for ((i, mysticeti_authority), sui_authority_name) in authorities
        .iter()
        .enumerate()
        .zip_debug_eq(sui_committee(epoch, validators).names())
    {
        if sui_authority_name.0 != mysticeti_authority.authority_name.to_bytes() {
            error!(
                "Mismatched authority order between Sui and Mysticeti! Index {}, Mysticeti authority {:?}\nSui authority name {}",
                i, mysticeti_authority, sui_authority_name
            );
        }
    }

    ConsensusCommittee::new(epoch as consensus_config::Epoch, authorities)
}

fn validator_as_p2p_peers<'a>(
    validators: impl IntoIterator<Item = &'a EpochStartValidatorInfoV1>,
    excluding_self: AuthorityName,
) -> Vec<(PeerId, Multiaddr)> {
    validators
        .into_iter()
        .filter(|validator| validator.authority_name() != excluding_self)
        .map(|validator| (validator.peer_id(), validator.p2p_address.clone()))
        .collect()
}

fn authority_names_to_peer_ids<'a>(
    validators: impl IntoIterator<Item = &'a EpochStartValidatorInfoV1>,
) -> HashMap<AuthorityName, PeerId> {
    validators
        .into_iter()
        .map(|validator| (validator.authority_name(), validator.peer_id()))
        .collect()
}

fn authority_names_to_hostnames<'a>(
    validators: impl IntoIterator<Item = &'a EpochStartValidatorInfoV1>,
) -> HashMap<AuthorityName, String> {
    validators
        .into_iter()
        .map(|validator| (validator.authority_name(), validator.hostname.clone()))
        .collect()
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

    pub fn peer_id(&self) -> PeerId {
        PeerId(self.narwhal_network_pubkey.0.to_bytes())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct EpochStartValidatorInfoV2 {
    pub info: EpochStartValidatorInfoV1,
    pub pq_pubkeys: EpochStartValidatorPqPubkeysV1,
}

impl EpochStartValidatorInfoV2 {
    pub fn pq_public_key(&self, role: ValidatorPqPubkeyRole) -> Option<ValidatorPqPublicKey> {
        let bytes = self.pq_pubkeys.get(role)?;
        match ValidatorPqPublicKey::from_bytes(bytes) {
            Ok(pubkey) => Some(pubkey),
            Err(_) => {
                warn!(
                    validator = ?self.info.sui_address,
                    ?role,
                    "Ignoring post-quantum public key of an unsupported scheme",
                );
                None
            }
        }
    }
}

/// This type holds the current post-quantum public keys of a validator. Each key is stored as the bytes that the
/// validator registered, `SignatureScheme::flag() || public key bytes`, so that a binary can load
/// keys of schemes that it does not support. The accessors skip such keys.
#[derive(Serialize, Deserialize, Clone, Default, Eq, PartialEq)]
pub struct EpochStartValidatorPqPubkeysV1 {
    pub protocol: Option<Vec<u8>>,
    pub network: Option<Vec<u8>>,
    pub worker: Option<Vec<u8>>,
}

impl EpochStartValidatorPqPubkeysV1 {
    pub fn get(&self, role: ValidatorPqPubkeyRole) -> Option<&[u8]> {
        match role {
            ValidatorPqPubkeyRole::Protocol => self.protocol.as_deref(),
            ValidatorPqPubkeyRole::Network => self.network.as_deref(),
            ValidatorPqPubkeyRole::Worker => self.worker.as_deref(),
        }
    }

    pub fn set(&mut self, role: ValidatorPqPubkeyRole, pubkey: Option<Vec<u8>>) {
        match role {
            ValidatorPqPubkeyRole::Protocol => self.protocol = pubkey,
            ValidatorPqPubkeyRole::Network => self.network = pubkey,
            ValidatorPqPubkeyRole::Worker => self.worker = pubkey,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.protocol.is_none() && self.network.is_none() && self.worker.is_none()
    }
}

/// Prints the scheme flag, the length and a prefix of each key, because the node logs the epoch
/// start state and a post-quantum key is about 2 KB.
impl fmt::Debug for EpochStartValidatorPqPubkeysV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Key<'a>(Option<&'a [u8]>);
        impl fmt::Debug for Key<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let Some(bytes) = self.0 else {
                    return write!(f, "None");
                };
                for byte in bytes.iter().take(9) {
                    write!(f, "{byte:02x}")?;
                }
                write!(f, "..({} bytes)", bytes.len())
            }
        }
        f.debug_struct("EpochStartValidatorPqPubkeysV1")
            .field("protocol", &Key(self.protocol.as_deref()))
            .field("network", &Key(self.network.as_deref()))
            .field("worker", &Key(self.worker.as_deref()))
            .finish()
    }
}

#[cfg(test)]
mod test {
    use crate::base_types::SuiAddress;
    use crate::committee::CommitteeTrait;
    use crate::crypto::{AuthorityKeyPair, NetworkKeyPair, get_key_pair};
    use crate::sui_system_state::epoch_start_sui_system_state::{
        EpochStartSystemState, EpochStartSystemStateTrait, EpochStartSystemStateV1,
        EpochStartValidatorInfoV1, EpochStartValidatorPqPubkeysV1,
    };
    use crate::sui_system_state::validator_pq_pubkey::{
        ValidatorPqPubkeyRole, ValidatorPqPublicKey,
    };
    use fastcrypto::traits::{KeyPair, ToFromBytes};
    use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
    use mysten_network::Multiaddr;
    use rand::thread_rng;
    use std::collections::HashMap;
    use sui_protocol_config::ProtocolVersion;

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

    fn validator_infos(count: usize) -> Vec<EpochStartValidatorInfoV1> {
        (0..count)
            .map(|i| {
                let (sui_address, protocol_key): (SuiAddress, AuthorityKeyPair) = get_key_pair();
                let network_key = NetworkKeyPair::generate(&mut thread_rng());
                EpochStartValidatorInfoV1 {
                    sui_address,
                    protocol_pubkey: protocol_key.public().clone(),
                    narwhal_network_pubkey: network_key.public().clone(),
                    narwhal_worker_pubkey: network_key.public().clone(),
                    sui_net_address: Multiaddr::empty(),
                    p2p_address: Multiaddr::empty(),
                    narwhal_primary_address: Multiaddr::empty(),
                    narwhal_worker_address: Multiaddr::empty(),
                    voting_power: 10_000 / count as u64,
                    hostname: format!("host-{i}"),
                }
            })
            .collect()
    }

    fn v1_state(validators: Vec<EpochStartValidatorInfoV1>) -> EpochStartSystemState {
        EpochStartSystemState::new_v1(
            7,
            ProtocolVersion::MAX.as_u64(),
            1_000,
            false,
            100,
            86_400_000,
            validators,
        )
    }

    fn pq_pubkey(seed: u8) -> ValidatorPqPublicKey {
        ValidatorPqPublicKey::MLDSA65(
            MLDSA65KeyPair::from_bytes(&[seed; 32])
                .unwrap()
                .public()
                .clone(),
        )
    }

    #[test]
    fn test_epoch_start_state_without_pq_pubkeys_stays_v1() {
        let validators = validator_infos(4);
        let state = v1_state(validators.clone())
            .with_pq_pubkeys(|_| EpochStartValidatorPqPubkeysV1::default());
        assert_eq!(state, v1_state(validators));
        assert!(
            state
                .get_authority_names_to_pq_public_keys(ValidatorPqPubkeyRole::Network)
                .is_empty()
        );
        assert!(state.get_peer_ids_to_pq_network_public_keys().is_empty());
    }

    #[test]
    fn test_epoch_start_state_with_pq_pubkeys() {
        let validators = validator_infos(4);
        let network_key = pq_pubkey(1);
        let worker_key = pq_pubkey(2);
        let protocol_key = pq_pubkey(3);
        let mut unsupported_key = protocol_key.to_bytes();
        unsupported_key[0] = 0xff;

        let mut pq_pubkeys = HashMap::new();
        pq_pubkeys.insert(
            validators[0].sui_address,
            EpochStartValidatorPqPubkeysV1 {
                protocol: None,
                network: Some(network_key.to_bytes()),
                worker: Some(worker_key.to_bytes()),
            },
        );
        pq_pubkeys.insert(
            validators[1].sui_address,
            EpochStartValidatorPqPubkeysV1 {
                protocol: Some(protocol_key.to_bytes()),
                network: Some(unsupported_key),
                worker: None,
            },
        );
        let state = v1_state(validators.clone())
            .with_pq_pubkeys(|address| pq_pubkeys.remove(&address).unwrap_or_default());
        assert!(matches!(state, EpochStartSystemState::V2(_)));

        let v1 = v1_state(validators.clone());
        assert_eq!(state.epoch(), v1.epoch());
        assert_eq!(state.protocol_version(), v1.protocol_version());
        assert_eq!(state.reference_gas_price(), v1.reference_gas_price());
        assert_eq!(state.safe_mode(), v1.safe_mode());
        assert_eq!(
            state.epoch_start_timestamp_ms(),
            v1.epoch_start_timestamp_ms()
        );
        assert_eq!(state.epoch_duration_ms(), v1.epoch_duration_ms());
        assert_eq!(
            format!("{:?}", state.get_sui_committee_with_network_metadata()),
            format!("{:?}", v1.get_sui_committee_with_network_metadata())
        );
        assert_eq!(
            state.get_validator_as_p2p_peers(validators[0].authority_name()),
            v1.get_validator_as_p2p_peers(validators[0].authority_name())
        );
        assert_eq!(
            state.get_validator_addresses(),
            v1.get_validator_addresses()
        );
        assert_eq!(state.get_sui_committee(), v1.get_sui_committee());
        assert_eq!(
            bcs::to_bytes(&state.get_consensus_committee()).unwrap(),
            bcs::to_bytes(&v1.get_consensus_committee()).unwrap()
        );
        assert_eq!(
            state.get_authority_names_to_peer_ids(),
            v1.get_authority_names_to_peer_ids()
        );
        assert_eq!(
            state.get_authority_names_to_hostnames(),
            v1.get_authority_names_to_hostnames()
        );

        assert_eq!(
            state.get_authority_names_to_pq_public_keys(ValidatorPqPubkeyRole::Network),
            HashMap::from([(validators[0].authority_name(), network_key.clone())])
        );
        assert_eq!(
            state.get_authority_names_to_pq_public_keys(ValidatorPqPubkeyRole::Worker),
            HashMap::from([(validators[0].authority_name(), worker_key)])
        );
        assert_eq!(
            state.get_authority_names_to_pq_public_keys(ValidatorPqPubkeyRole::Protocol),
            HashMap::from([(validators[1].authority_name(), protocol_key)])
        );
        assert_eq!(
            state.get_peer_ids_to_pq_network_public_keys(),
            HashMap::from([(validators[0].peer_id(), network_key)])
        );

        assert!(format!("{state:?}").len() < 8_000);

        let bytes = bcs::to_bytes(&state).unwrap();
        let decoded: EpochStartSystemState = bcs::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, state);

        let next = state.new_at_next_epoch_for_testing();
        assert_eq!(next.epoch(), state.epoch() + 1);
        assert_eq!(
            next.get_peer_ids_to_pq_network_public_keys(),
            state.get_peer_ids_to_pq_network_public_keys()
        );
    }

    #[test]
    fn test_epoch_start_state_v1_variant_index_is_zero() {
        let bytes = bcs::to_bytes(&v1_state(validator_infos(2))).unwrap();
        assert_eq!(bytes[0], 0);
    }
}
