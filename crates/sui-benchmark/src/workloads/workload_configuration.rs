// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::bank::BenchmarkBank;
use crate::drivers::{Interval, SubmissionAmplification};
use crate::options::{Opts, RunSpec};
use crate::system_state_observer::SystemStateObserver;
use crate::workloads::addr_bal_deposit::{AddrBalDepositConfig, AddrBalDepositWorkloadBuilder};
use crate::workloads::batch_payment::BatchPaymentWorkloadBuilder;
use crate::workloads::delegation::DelegationWorkloadBuilder;
use crate::workloads::gas_double_spend::{GasDoubleSpendSubmission, GasDoubleSpendWorkloadBuilder};
use crate::workloads::shared_counter::SharedCounterWorkloadBuilder;
use crate::workloads::slow::SlowWorkloadBuilder;
use crate::workloads::transfer_object::TransferObjectWorkloadBuilder;
use crate::workloads::{ExpectedFailureType, GroupID, WorkloadBuilderInfo, WorkloadInfo};
use anyhow::{Result, bail};
use futures::future::join_all;
use mysten_common::ZipDebugEqIteratorExt;
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;
use sui_types::base_types::SuiAddress;
use tracing::info;

use super::adversarial::{AdversarialPayloadCfg, AdversarialWorkloadBuilder};
use super::composite::{CompositeWorkloadBuilder, CompositeWorkloadConfig};
use super::expected_failure::{ExpectedFailurePayloadCfg, ExpectedFailureWorkloadBuilder};
use super::large_transaction::LargeTransactionWorkloadBuilder;
use super::randomized_transaction::RandomizedTransactionWorkloadBuilder;
use super::randomness::RandomnessWorkloadBuilder;
use super::shared_object_deletion::SharedCounterDeletionWorkloadBuilder;

#[derive(Debug, Default)]
pub struct WorkloadWeights {
    pub shared_counter: u32,
    pub transfer_object: u32,
    pub delegation: u32,
    pub batch_payment: u32,
    pub shared_deletion: u32,
    pub adversarial: u32,
    pub large_transaction: u32,
    pub expected_failure: u32,
    pub randomness: u32,
    pub randomized_transaction: u32,
    pub slow: u32,
    pub conflicting_transfer: u32,
    pub composite: u32,
    pub gas_double_spend: u32,
}

pub struct WorkloadConfig {
    pub group: u32,
    pub num_workers: u64,
    pub num_transfer_accounts: u64,
    pub weights: WorkloadWeights,
    pub adversarial_cfg: AdversarialPayloadCfg,
    pub large_transaction_size_bytes: u64,
    pub expected_failure_cfg: ExpectedFailurePayloadCfg,
    pub batch_payment_size: u32,
    pub shared_counter_hotness_factor: u32,
    pub num_shared_counters: Option<u64>,
    pub shared_counter_max_tip: u64,
    pub shared_counter_gas_price_multiplier: f64,
    pub num_contested_objects: u64,
    pub randomized_transaction_concurrency: u64,
    pub gas_double_spend_copies: usize,
    pub gas_double_spend_submission: GasDoubleSpendSubmission,
    pub target_qps: u64,
    pub in_flight_ratio: u64,
    pub duration: Interval,
    pub composite_config: Option<super::composite::CompositeWorkloadConfig>,
    pub deposit_target_addresses: Vec<SuiAddress>,
    pub deposit_seed_sui: u64,
}
impl WorkloadConfig {
    /// Checks the settings that enabled workloads need. A setting of a disabled workload is not
    /// checked. Deposit mode and a group without load build none of the checked workloads.
    pub fn validate(&self) -> Result<()> {
        if !self.deposit_target_addresses.is_empty()
            || self.target_qps == 0
            || self.num_workers == 0
            || self.in_flight_ratio == 0
        {
            return Ok(());
        }
        if self.weights.batch_payment > 0 && self.batch_payment_size == 0 {
            bail!("batch payment size must be at least 1");
        }
        if (self.weights.transfer_object > 0 || self.weights.expected_failure > 0)
            && self.num_transfer_accounts < 2
        {
            bail!(
                "transfer object and expected failure workloads need at least 2 transfer accounts, got {}",
                self.num_transfer_accounts
            );
        }
        Ok(())
    }
}

pub struct WorkloadConfiguration;

impl WorkloadConfiguration {
    pub async fn configure(
        bank: BenchmarkBank,
        opts: &Opts,
        system_state_observer: Arc<SystemStateObserver>,
    ) -> Result<BTreeMap<GroupID, Vec<WorkloadInfo>>> {
        let mut workload_builders = vec![];
        let mut submission_amplification_by_group = BTreeMap::new();

        // Create the workload builders for each Run spec
        match opts.run_spec.clone() {
            RunSpec::Bench {
                num_of_benchmark_groups,
                shared_counter,
                shared_deletion,
                transfer_object,
                delegation,
                batch_payment,
                adversarial,
                large_transaction,
                large_transaction_size_bytes,
                expected_failure,
                randomness,
                randomized_transaction,
                slow,
                conflicting_transfer,
                composite,
                gas_double_spend,
                shared_counter_hotness_factor,
                num_shared_counters,
                shared_counter_max_tip,
                shared_counter_gas_price_multiplier,
                num_contested_objects,
                gas_double_spend_copies,
                gas_double_spend_submission,
                batch_payment_size,
                adversarial_cfg,
                expected_failure_type,
                target_qps,
                num_workers,
                in_flight_ratio,
                amplification_probability,
                amplification_validators_per_tx,
                duplicate_probability,
                duplicate_copies_per_validator,
                validator_selection,
                duration,
                deposit_target_address,
                deposit_seed_sui,
            } => {
                info!(
                    "Number of benchmark groups to run: {}",
                    num_of_benchmark_groups
                );

                // Creating the workload builders for each benchmark group. The workloads for each
                // benchmark group will run in the same time for the same duration.
                for workload_group in 0..num_of_benchmark_groups {
                    let i = workload_group as usize;
                    let submission_amplification = SubmissionAmplification::new(
                        amplification_probability[i],
                        amplification_validators_per_tx[i],
                        duplicate_probability[i],
                        duplicate_copies_per_validator[i],
                        validator_selection[i],
                    )?;
                    if opts.use_fullnode_for_execution && submission_amplification.is_enabled() {
                        bail!(
                            "duplicate/amplified validator submissions are only supported with local validator execution; set --use-fullnode-for-execution false"
                        );
                    }
                    if submission_amplification.is_enabled() {
                        info!(
                            "Benchmark group {} submission amplification: {:?}, expected validator submission multiplier {:.2}",
                            workload_group,
                            submission_amplification,
                            submission_amplification.expected_submission_multiplier()
                        );
                    }
                    submission_amplification_by_group
                        .insert(workload_group, submission_amplification);

                    let config = WorkloadConfig {
                        group: workload_group,
                        num_workers: num_workers[i],
                        num_transfer_accounts: opts.num_transfer_accounts,
                        weights: WorkloadWeights {
                            shared_counter: shared_counter[i],
                            transfer_object: transfer_object[i],
                            delegation: delegation[i],
                            batch_payment: batch_payment[i],
                            shared_deletion: shared_deletion[i],
                            adversarial: adversarial[i],
                            large_transaction: large_transaction[i],
                            expected_failure: expected_failure[i],
                            randomness: randomness[i],
                            randomized_transaction: randomized_transaction[i],
                            slow: slow[i],
                            conflicting_transfer: conflicting_transfer[i],
                            composite: composite[i],
                            gas_double_spend: gas_double_spend[i],
                        },
                        large_transaction_size_bytes: large_transaction_size_bytes[i],
                        adversarial_cfg: AdversarialPayloadCfg::from_str(&adversarial_cfg[i])
                            .unwrap(),
                        expected_failure_cfg: ExpectedFailurePayloadCfg {
                            failure_type: ExpectedFailureType::try_from(expected_failure_type[i])
                                .unwrap(),
                        },
                        batch_payment_size: batch_payment_size[i],
                        shared_counter_hotness_factor: shared_counter_hotness_factor[i],
                        num_shared_counters: num_shared_counters.as_ref().map(|n| n[i]),
                        shared_counter_max_tip: shared_counter_max_tip[i],
                        shared_counter_gas_price_multiplier: shared_counter_gas_price_multiplier[i],
                        num_contested_objects: num_contested_objects[i],
                        randomized_transaction_concurrency: 4,
                        gas_double_spend_copies: gas_double_spend_copies[i],
                        gas_double_spend_submission: GasDoubleSpendSubmission::from_str(
                            &gas_double_spend_submission[i],
                        )
                        .unwrap(),
                        target_qps: target_qps[i],
                        in_flight_ratio: in_flight_ratio[i],
                        duration: duration[i],
                        composite_config: if composite[i] > 0 {
                            Some(CompositeWorkloadConfig::balanced())
                        } else {
                            None
                        },
                        deposit_target_addresses: deposit_target_address
                            .as_ref()
                            .map(|addrs| {
                                addrs
                                    .iter()
                                    .map(|addr| {
                                        SuiAddress::from_str(addr)
                                            .expect("Invalid deposit target address format")
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                        deposit_seed_sui,
                    };
                    let builders =
                        Self::create_workload_builders(config, system_state_observer.clone())
                            .await?;
                    workload_builders.extend(builders);
                }

                Self::build(
                    workload_builders,
                    bank,
                    system_state_observer,
                    opts.gas_request_chunk_size,
                    submission_amplification_by_group,
                )
                .await
            }
        }
    }

    pub async fn build(
        workload_builders: Vec<Option<WorkloadBuilderInfo>>,
        mut bank: BenchmarkBank,
        system_state_observer: Arc<SystemStateObserver>,
        gas_request_chunk_size: u64,
        submission_amplification_by_group: BTreeMap<GroupID, SubmissionAmplification>,
    ) -> Result<BTreeMap<GroupID, Vec<WorkloadInfo>>> {
        // Generate the workloads and init them. Gas coin splits are setup transactions and
        // pay the setup gas price so they are not queued behind the workload's transactions.
        let setup_gas_price = system_state_observer.setup_gas_price();
        let (workload_params, workload_builders): (Vec<_>, Vec<_>) = workload_builders
            .into_iter()
            .flatten()
            .map(|x| (x.workload_params, x.workload_builder))
            .unzip();
        let workloads = bank
            .generate(workload_builders, setup_gas_price, gas_request_chunk_size)
            .await?;
        let init_futures = workloads.into_iter().map(|mut workload| {
            let execution_proxy = bank.execution_proxy.clone();
            let fullnode_proxies = bank.fullnode_proxies.clone();
            let observer = system_state_observer.clone();
            async move {
                workload
                    .init(execution_proxy, fullnode_proxies, observer)
                    .await;
                workload
            }
        });
        let workloads: Vec<_> = join_all(init_futures).await;
        let all_workloads = workloads.into_iter().zip_debug_eq(workload_params).fold(
            BTreeMap::<GroupID, Vec<WorkloadInfo>>::new(),
            |mut acc, (workload, workload_params)| {
                let w = WorkloadInfo {
                    submission_amplification: submission_amplification_by_group
                        .get(&workload_params.group)
                        .copied()
                        .unwrap_or_default(),
                    workload,
                    workload_params,
                };

                acc.entry(w.workload_params.group).or_default().push(w);
                acc
            },
        );

        Ok(all_workloads)
    }

    pub async fn create_workload_builders(
        config: WorkloadConfig,
        system_state_observer: Arc<SystemStateObserver>,
    ) -> Result<Vec<Option<WorkloadBuilderInfo>>> {
        config.validate()?;
        let WorkloadConfig {
            group,
            num_workers,
            num_transfer_accounts,
            weights,
            adversarial_cfg,
            large_transaction_size_bytes,
            expected_failure_cfg,
            batch_payment_size,
            shared_counter_hotness_factor,
            num_shared_counters,
            shared_counter_max_tip,
            shared_counter_gas_price_multiplier,
            num_contested_objects: _,
            randomized_transaction_concurrency,
            gas_double_spend_copies,
            gas_double_spend_submission,
            target_qps,
            in_flight_ratio,
            duration,
            composite_config,
            deposit_target_addresses,
            deposit_seed_sui,
        } = config;
        tracing::info!(
            "Workload Configuration weights {:?} target_qps: {:?} num_workers: {:?} duration: {:?}",
            weights,
            target_qps,
            num_workers,
            duration
        );
        let reference_gas_price = system_state_observer.state.borrow().reference_gas_price;

        if !deposit_target_addresses.is_empty() {
            info!(
                "Deposit target address mode: all traffic deposits to {} addresses",
                deposit_target_addresses.len()
            );
            let config = AddrBalDepositConfig {
                target_addresses: deposit_target_addresses,
                deposit_amount: 1000,
                seed_amount: deposit_seed_sui * sui_types::gas_coin::MIST_PER_SUI,
                metrics: None,
            };
            return Ok(vec![AddrBalDepositWorkloadBuilder::build_info(
                config,
                target_qps,
                num_workers,
                in_flight_ratio,
                duration,
                group,
            )]);
        }

        let total_weight = weights.shared_counter
            + weights.shared_deletion
            + weights.transfer_object
            + weights.delegation
            + weights.batch_payment
            + weights.adversarial
            + weights.large_transaction
            + weights.randomness
            + weights.expected_failure
            + weights.randomized_transaction
            + weights.slow
            + weights.conflicting_transfer
            + weights.composite
            + weights.gas_double_spend;
        let mut workload_builders = vec![];
        let shared_workload = SharedCounterWorkloadBuilder::from(
            weights.shared_counter as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            shared_counter_hotness_factor,
            num_shared_counters,
            shared_counter_max_tip,
            shared_counter_gas_price_multiplier,
            reference_gas_price,
            duration,
            group,
        );
        workload_builders.push(shared_workload);
        let shared_deletion_workload = SharedCounterDeletionWorkloadBuilder::from(
            weights.shared_deletion as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            shared_counter_hotness_factor,
            shared_counter_max_tip,
            reference_gas_price,
            duration,
            group,
        );
        workload_builders.push(shared_deletion_workload);
        let transfer_workload = TransferObjectWorkloadBuilder::from(
            weights.transfer_object as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            num_transfer_accounts,
            duration,
            group,
        );
        workload_builders.push(transfer_workload);
        let delegation_workload = DelegationWorkloadBuilder::from(
            weights.delegation as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            duration,
            group,
        );
        workload_builders.push(delegation_workload);
        let batch_payment_workload = BatchPaymentWorkloadBuilder::from(
            weights.batch_payment as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            batch_payment_size,
            duration,
            group,
        );
        workload_builders.push(batch_payment_workload);
        let adversarial_workload = AdversarialWorkloadBuilder::from(
            weights.adversarial as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            adversarial_cfg,
            duration,
            group,
        );
        workload_builders.push(adversarial_workload);
        let large_transaction_workload = LargeTransactionWorkloadBuilder::from(
            weights.large_transaction as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            large_transaction_size_bytes,
            duration,
            group,
        );
        workload_builders.push(large_transaction_workload);
        let randomness_workload = RandomnessWorkloadBuilder::from(
            weights.randomness as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            reference_gas_price,
            duration,
            group,
        );
        workload_builders.push(randomness_workload);
        let expected_failure_workload = ExpectedFailureWorkloadBuilder::from(
            weights.expected_failure as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            num_transfer_accounts,
            expected_failure_cfg,
            duration,
            group,
        );
        workload_builders.push(expected_failure_workload);
        let randomized_transaction_workload = RandomizedTransactionWorkloadBuilder::from(
            weights.randomized_transaction as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            reference_gas_price,
            duration,
            group,
            randomized_transaction_concurrency,
        );
        workload_builders.push(randomized_transaction_workload);
        let gas_double_spend_workload = GasDoubleSpendWorkloadBuilder::from(
            weights.gas_double_spend as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            gas_double_spend_copies,
            reference_gas_price,
            gas_double_spend_submission,
            duration,
            group,
        );
        workload_builders.push(gas_double_spend_workload);
        let slow_workload = SlowWorkloadBuilder::from(
            weights.slow as f32 / total_weight as f32,
            target_qps,
            num_workers,
            in_flight_ratio,
            duration,
            group,
        );
        workload_builders.push(slow_workload);
        if let Some(config) = composite_config {
            let composite_workload = CompositeWorkloadBuilder::from(
                weights.composite as f32 / total_weight as f32,
                target_qps,
                num_workers,
                in_flight_ratio,
                config,
                reference_gas_price,
                duration,
                group,
            );
            workload_builders.push(composite_workload);
        }
        Ok(workload_builders)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(
        weights: WorkloadWeights,
        num_transfer_accounts: u64,
        batch_payment_size: u32,
    ) -> WorkloadConfig {
        WorkloadConfig {
            group: 0,
            num_workers: 1,
            num_transfer_accounts,
            weights,
            adversarial_cfg: AdversarialPayloadCfg::from_str("0-1.0").unwrap(),
            large_transaction_size_bytes: 0,
            expected_failure_cfg: ExpectedFailurePayloadCfg {
                failure_type: ExpectedFailureType::try_from(0).unwrap(),
            },
            batch_payment_size,
            shared_counter_hotness_factor: 0,
            num_shared_counters: None,
            shared_counter_max_tip: 0,
            shared_counter_gas_price_multiplier: 1.0,
            num_contested_objects: 0,
            randomized_transaction_concurrency: 1,
            gas_double_spend_copies: 2,
            gas_double_spend_submission: GasDoubleSpendSubmission::default(),
            target_qps: 1,
            in_flight_ratio: 1,
            duration: Interval::from_str("unbounded").unwrap(),
            composite_config: None,
            deposit_target_addresses: vec![],
            deposit_seed_sui: 0,
        }
    }

    #[test]
    fn validate_checks_settings_of_enabled_workloads_only() {
        let transfer = || WorkloadWeights {
            transfer_object: 1,
            ..Default::default()
        };
        let expected_failure = || WorkloadWeights {
            expected_failure: 1,
            ..Default::default()
        };
        let batch_payment = || WorkloadWeights {
            batch_payment: 1,
            ..Default::default()
        };
        let shared_counter = || WorkloadWeights {
            shared_counter: 1,
            ..Default::default()
        };

        assert!(config(transfer(), 2, 0).validate().is_ok());
        assert!(config(transfer(), 1, 15).validate().is_err());
        assert!(config(expected_failure(), 1, 15).validate().is_err());
        assert!(config(batch_payment(), 0, 1).validate().is_ok());
        assert!(config(batch_payment(), 0, 0).validate().is_err());
        assert!(config(shared_counter(), 0, 0).validate().is_ok());

        let mut deposit = config(transfer(), 1, 0);
        deposit.deposit_target_addresses = vec![SuiAddress::ZERO];
        assert!(deposit.validate().is_ok());
        let mut no_load = config(transfer(), 1, 0);
        no_load.target_qps = 0;
        assert!(no_load.validate().is_ok());
        let mut no_workers = config(transfer(), 1, 0);
        no_workers.num_workers = 0;
        assert!(no_workers.validate().is_ok());
        let mut no_in_flight = config(transfer(), 1, 0);
        no_in_flight.in_flight_ratio = 0;
        assert!(no_in_flight.validate().is_ok());
    }
}
