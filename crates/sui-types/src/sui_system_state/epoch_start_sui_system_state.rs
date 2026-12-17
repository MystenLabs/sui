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
use mysten_common::ZipDebugEqIteratorExt;
use serde::{Deserialize, Serialize};
use sui_protocol_config::{ProtocolConfig, ProtocolVersion};
use tracing::error;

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
    /// The consensus committee for consensus TLS. With `consensus_pq_network_keys` on, each
    /// authority carries its validator's Network-role post-quantum key as its key on record.
    fn get_consensus_committee_with_pq_network_keys(
        &self,
        protocol_config: &ProtocolConfig,
    ) -> ConsensusCommittee;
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
        })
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

    fn get_consensus_committee_with_pq_network_keys(
        &self,
        _protocol_config: &ProtocolConfig,
    ) -> ConsensusCommittee {
        self.get_consensus_committee()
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
}

/// This state holds an `EpochStartSystemStateV1` and the post-quantum public keys of the
/// committee.
///
/// The keys are dynamic fields under the Sui system state object. The node reads them when it
/// builds this state, so that code that needs a key during the epoch does not read the store.
///
/// The keys of a stored state can be empty: a key that this binary cannot parse is left out
/// when the state is read.
#[derive(Serialize, Deserialize, Debug, Eq, PartialEq)]
pub struct EpochStartSystemStateV2 {
    state: EpochStartSystemStateV1,
    validator_pq_pubkeys: CommitteePqPublicKeys,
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

    fn get_consensus_committee_with_pq_network_keys(
        &self,
        protocol_config: &ProtocolConfig,
    ) -> ConsensusCommittee {
        let committee = self.state.get_consensus_committee();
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
    use crate::crypto::{AuthorityKeyPair, NetworkKeyPair, VALIDATOR_MLDSA44_FLAG, get_key_pair};
    use crate::sui_system_state::epoch_start_sui_system_state::{
        EpochStartSystemState, EpochStartSystemStateTrait, EpochStartSystemStateV1,
        EpochStartValidatorInfoV1,
    };
    use crate::sui_system_state::validator_pq_pubkey::{
        CommitteePqPublicKeys, ValidatorPqPubkeyRole, ValidatorPqPublicKey,
    };
    use consensus_config::PqNetworkPublicKey;
    use fastcrypto::traits::{KeyPair, ToFromBytes};
    use fastcrypto_pq::mldsa44::MLDSA44KeyPair;
    use mysten_network::Multiaddr;
    use rand::thread_rng;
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
    // The state still deserializes, without those entries.
    #[test]
    fn test_stored_v2_state_skips_unknown_pq_public_keys() {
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
            ((authorities[0], worker), unknown_scheme),
            ((authorities[1], unknown_role), pubkey_bytes.clone()),
            ((authorities[2], worker), pubkey_bytes.clone()),
        ]);
        let bytes = [
            vec![1],
            inner_bytes.clone(),
            bcs::to_bytes(&stored).unwrap(),
        ]
        .concat();

        let state: EpochStartSystemState = bcs::from_bytes(&bytes).unwrap();
        let pubkey = ValidatorPqPublicKey::from_bytes(&pubkey_bytes).unwrap();
        let expected = v1.with_validator_pq_pubkeys(CommitteePqPublicKeys::from(BTreeMap::from([
            (
                (authorities[0], ValidatorPqPubkeyRole::Network),
                pubkey.clone(),
            ),
            ((authorities[2], ValidatorPqPubkeyRole::Worker), pubkey),
        ])));
        assert_eq!(state, expected);

        // The stored form of a state that this binary writes is the form that it reads.
        let stored = BTreeMap::from([
            ((authorities[0], network), pubkey_bytes.clone()),
            ((authorities[2], worker), pubkey_bytes),
        ]);
        let bytes = [
            vec![1],
            inner_bytes.clone(),
            bcs::to_bytes(&stored).unwrap(),
        ]
        .concat();
        assert_eq!(bcs::to_bytes(&expected).unwrap(), bytes);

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
        // The node logs the committee, so a record prints short.
        let record = expected(authorities[0]).unwrap();
        assert!(format!("{record:?}").len() < 32, "{record:?}");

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
