// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::account_key::{AccountKeys, AccountRole};
use async_trait::async_trait;
use mysten_common::ZipDebugEqIteratorExt;
use rand::seq::IteratorRandom;
use tracing::error;

use std::collections::HashMap;
use std::sync::Arc;

use crate::drivers::Interval;
use crate::system_state_observer::SystemStateObserver;
use crate::util::make_transfer_object_transaction;
use crate::workloads::payload::Payload;
use crate::workloads::workload::WorkloadBuilder;
use crate::workloads::workload::{
    ESTIMATED_COMPUTATION_COST, ExpectedFailureType, MAX_GAS_FOR_TESTING, STORAGE_COST_PER_COIN,
    Workload,
};
use crate::workloads::{Gas, GasCoinConfig, WorkloadBuilderInfo, WorkloadParams};
use crate::{ExecutionEffects, ValidatorProxy};
use sui_types::{
    base_types::{ObjectRef, SuiAddress},
    crypto::SuiKeyPair,
    transaction::Transaction,
};

/// TODO: This should be the amount that is being transferred instead of MAX_GAS.
/// Number of mist sent to each address on each batch transfer
const _TRANSFER_AMOUNT: u64 = 1;

/// Returns the account after `address` in `gas`, wrapping around, so that the object visits
/// every transfer account in turn and each account signs an equal share of the transfers.
fn next_account(gas: &[Gas], address: SuiAddress) -> SuiAddress {
    let index = gas.iter().position(|x| x.1 == address).unwrap();
    gas[(index + 1) % gas.len()].1
}

#[derive(Debug)]
pub struct TransferObjectTestPayload {
    transfer_object: ObjectRef,
    transfer_from: SuiAddress,
    transfer_to: SuiAddress,
    gas: Vec<Gas>,
    system_state_observer: Arc<SystemStateObserver>,
}

impl Payload for TransferObjectTestPayload {
    fn make_new_payload(&mut self, effects: &ExecutionEffects) {
        if !effects.is_ok() {
            effects.print_gas_summary();
            error!("Transfer tx failed... Status: {:?}", effects.status());
        }

        let recipient = next_account(&self.gas, self.transfer_to);
        let updated_gas: Vec<Gas> = self
            .gas
            .iter()
            .map(|x| {
                if x.1 == self.transfer_from {
                    (effects.gas_object().0, self.transfer_from, x.2.clone())
                } else {
                    x.clone()
                }
            })
            .collect();
        self.transfer_object = effects
            .mutated()
            .iter()
            .find(|(object_ref, _)| object_ref.0 == self.transfer_object.0)
            .map(|x| x.0)
            .unwrap();
        self.transfer_from = self.transfer_to;
        self.transfer_to = recipient;
        self.gas = updated_gas;
    }
    fn make_transaction(&mut self) -> Transaction {
        let (gas_obj, _, keypair) = self.gas.iter().find(|x| x.1 == self.transfer_from).unwrap();
        make_transfer_object_transaction(
            self.transfer_object,
            *gas_obj,
            self.transfer_from,
            keypair,
            self.transfer_to,
            self.system_state_observer
                .state
                .borrow()
                .reference_gas_price,
        )
    }
    fn get_failure_type(&self) -> Option<ExpectedFailureType> {
        None
    }
}

impl std::fmt::Display for TransferObjectTestPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "transfer_object")
    }
}

#[derive(Debug)]
pub struct TransferObjectWorkloadBuilder {
    accounts: AccountKeys,
    num_transfer_accounts: u64,
    num_payloads: u64,
}

impl TransferObjectWorkloadBuilder {
    pub fn from(
        workload_weight: f32,
        target_qps: u64,
        num_workers: u64,
        in_flight_ratio: u64,
        num_transfer_accounts: u64,
        duration: Interval,
        group: u32,
    ) -> Option<WorkloadBuilderInfo> {
        let target_qps = (workload_weight * target_qps as f32).ceil() as u64;
        let num_workers = (workload_weight * num_workers as f32).ceil() as u64;
        let max_ops = target_qps * in_flight_ratio;
        if max_ops == 0 || num_workers == 0 {
            None
        } else {
            let workload_params = WorkloadParams {
                target_qps,
                num_workers,
                max_ops,
                duration,
                group,
            };
            let workload_builder = Box::<dyn WorkloadBuilder<dyn Payload>>::from(Box::new(
                TransferObjectWorkloadBuilder {
                    accounts: AccountKeys::new("transfer_object", group),
                    num_transfer_accounts,
                    num_payloads: max_ops,
                },
            ));
            let builder_info = WorkloadBuilderInfo {
                workload_params,
                workload_builder,
            };
            Some(builder_info)
        }
    }
}

#[async_trait]
impl WorkloadBuilder<dyn Payload> for TransferObjectWorkloadBuilder {
    async fn generate_coin_config_for_init(&self) -> Vec<GasCoinConfig> {
        vec![]
    }
    async fn generate_coin_config_for_payloads(&self) -> Vec<GasCoinConfig> {
        let mut address_map = HashMap::new();
        // Have to include not just the coins that are going to be created and sent
        // but the coin being used as gas as well.
        let amount = MAX_GAS_FOR_TESTING
            + ESTIMATED_COMPUTATION_COST
            + STORAGE_COST_PER_COIN * (self.num_transfer_accounts + 1);
        // gas for payloads
        let mut payload_configs = vec![];
        for _i in 0..self.num_transfer_accounts {
            let (address, keypair) = self.accounts.new_key_pair(AccountRole::Load);
            let cloned_keypair: Arc<SuiKeyPair> = Arc::new(keypair);
            address_map.insert(address, cloned_keypair.clone());
            for _j in 0..self.num_payloads {
                payload_configs.push(GasCoinConfig {
                    amount,
                    address,
                    keypair: cloned_keypair.clone(),
                });
            }
        }

        let owner = *address_map.keys().choose(&mut rand::thread_rng()).unwrap();

        // transfer tokens
        let mut gas_configs = vec![];
        for _i in 0..self.num_payloads {
            let (address, keypair) = (owner, address_map.get(&owner).unwrap().clone());
            gas_configs.push(GasCoinConfig {
                amount,
                address,
                keypair: keypair.clone(),
            });
        }

        gas_configs.extend(payload_configs);
        gas_configs
    }
    async fn build(
        &self,
        _init_gas: Vec<Gas>,
        payload_gas: Vec<Gas>,
    ) -> Box<dyn Workload<dyn Payload>> {
        Box::<dyn Workload<dyn Payload>>::from(Box::new(TransferObjectWorkload {
            num_tokens: self.num_payloads,
            payload_gas,
        }))
    }
}

#[derive(Debug)]
pub struct TransferObjectWorkload {
    num_tokens: u64,
    payload_gas: Vec<Gas>,
}

#[async_trait]
impl Workload<dyn Payload> for TransferObjectWorkload {
    async fn init(
        &mut self,
        _execution_proxy: Arc<dyn ValidatorProxy + Sync + Send>,
        _fullnode_proxies: Vec<Arc<dyn ValidatorProxy + Sync + Send>>,
        _system_state_observer: Arc<SystemStateObserver>,
    ) {
        return;
    }
    async fn make_test_payloads(
        &self,
        _execution_proxy: Arc<dyn ValidatorProxy + Sync + Send>,
        _fullnode_proxies: Vec<Arc<dyn ValidatorProxy + Sync + Send>>,
        system_state_observer: Arc<SystemStateObserver>,
    ) -> Vec<Box<dyn Payload>> {
        let (transfer_tokens, payload_gas) = self.payload_gas.split_at(self.num_tokens as usize);
        let mut gas_by_address: HashMap<SuiAddress, Vec<Gas>> = HashMap::new();
        for gas in payload_gas.iter() {
            gas_by_address
                .entry(gas.1)
                .or_insert_with(|| Vec::with_capacity(1))
                .push(gas.clone());
        }

        let mut addresses: Vec<SuiAddress> = gas_by_address.keys().cloned().collect();
        addresses.sort();
        let mut transfer_gas: Vec<Vec<Gas>> = vec![];
        for i in 0..self.num_tokens {
            let mut account_transfer_gas = vec![];
            for address in addresses.iter() {
                account_transfer_gas.push(gas_by_address[address][i as usize].clone());
            }
            transfer_gas.push(account_transfer_gas);
        }
        let refs: Vec<(Vec<Gas>, Gas)> = transfer_gas
            .into_iter()
            .zip_debug_eq(transfer_tokens.iter())
            .map(|(g, t)| (g, t.clone()))
            .collect();
        refs.iter()
            .map(|(g, t)| {
                let from = t.1;
                let to = next_account(g, from);
                Box::new(TransferObjectTestPayload {
                    transfer_object: t.0,
                    transfer_from: from,
                    transfer_to: to,
                    gas: g.to_vec(),
                    system_state_observer: system_state_observer.clone(),
                })
            })
            .map(|b| Box::<dyn Payload>::from(b))
            .collect()
    }

    fn name(&self) -> &str {
        "TransferObject"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sui_types::base_types::random_object_ref;
    use sui_types::crypto::{AccountKeyPair, get_key_pair};

    #[test]
    fn next_account_visits_every_account_once_per_cycle() {
        let keypair = Arc::new(SuiKeyPair::Ed25519(get_key_pair::<AccountKeyPair>().1));
        let gas: Vec<Gas> = (0..5)
            .map(|_| {
                (
                    random_object_ref(),
                    SuiAddress::random_for_testing_only(),
                    keypair.clone(),
                )
            })
            .collect();
        let mut address = gas[0].1;
        for cycle in 0..3 {
            let mut visited = vec![];
            for _ in 0..gas.len() {
                address = next_account(&gas, address);
                visited.push(address);
            }
            let expected: Vec<SuiAddress> = (1..=gas.len()).map(|i| gas[i % gas.len()].1).collect();
            assert_eq!(visited, expected, "cycle {cycle}");
        }
    }
}
