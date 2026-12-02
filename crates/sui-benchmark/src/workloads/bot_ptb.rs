// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transactions shaped like mainnet arbitrage and market-maker bot PTBs. Each transaction
//! samples the input, MoveCall and type-argument counts of one of 75 real transactions from
//! the 2026-11-21 mainnet spikes and ends with a call that aborts with a configurable
//! probability, so most transactions are committed, charged gas and fail execution.

use crate::drivers::Interval;
use crate::system_state_observer::SystemStateObserver;
use crate::workloads::payload::Payload;
use crate::workloads::workload::{
    ESTIMATED_COMPUTATION_COST, MAX_BUDGET, MAX_GAS_FOR_TESTING, Workload, WorkloadBuilder,
};
use crate::workloads::{Gas, GasCoinConfig, WorkloadBuilderInfo, WorkloadParams};
use crate::{ExecutionEffects, ValidatorProxy};
use async_trait::async_trait;
use futures::future::join_all;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::{StructTag, TypeTag};
use mysten_common::ZipDebugEqIteratorExt;
use rand::rngs::SmallRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::SUI_FRAMEWORK_PACKAGE_ID;
use sui_types::base_types::{ObjectID, ObjectRef, SequenceNumber, SuiAddress};
use sui_types::crypto::{AccountKeyPair, get_key_pair};
use sui_types::digests::ChainIdentifier;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::execution_status::{ExecutionErrorKind, ExecutionFailure, ExecutionStatus};
use sui_types::gas_coin::GAS;
use sui_types::object::Owner;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::transaction::{
    Argument, Command, ObjectArg, ProgrammableTransaction, SharedObjectMutability, Transaction,
    TransactionData,
};
use tracing::{error, info};

pub const NUM_PACKAGES: usize = 10;
pub const CONFIGS_PER_PACKAGE: u64 = 16;
const GAS_BUDGET_UNITS: u64 = 200_000;
const SEED_BUDGETS: u64 = 250;
const ABORT_CODE: u64 = 1;
const COIN_TYPES: &[(&str, &str)] = &[
    ("usdc", "USDC"),
    ("wal", "WAL"),
    ("deep", "DEEP"),
    ("cetus", "CETUS"),
    ("btc", "BTC"),
    ("buck", "BUCK"),
    ("usdt", "USDT"),
    ("ns", "NS"),
];

#[derive(Debug, Clone)]
pub struct BotPtbConfig {
    pub gas_price_multiplier: f64,
    pub max_tip: u64,
    pub num_pools: u64,
    pub abort_probability: f64,
}

impl Default for BotPtbConfig {
    fn default() -> Self {
        Self {
            gas_price_multiplier: 1.0,
            max_tip: 0,
            num_pools: 32,
            abort_probability: 0.85,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BotPackage {
    pub id: ObjectID,
    pub pools: Vec<(ObjectID, SequenceNumber)>,
    pub configs: Vec<(ObjectID, SequenceNumber)>,
}

#[derive(Debug, Default)]
pub struct BotPtbStats {
    pub success: AtomicU64,
    pub aborted: AtomicU64,
    pub aborted_gas_charged: AtomicU64,
    pub cancelled: AtomicU64,
    pub unexpected_failure: AtomicU64,
}

pub static BOT_PTB_STATS: BotPtbStats = BotPtbStats {
    success: AtomicU64::new(0),
    aborted: AtomicU64::new(0),
    aborted_gas_charged: AtomicU64::new(0),
    cancelled: AtomicU64::new(0),
    unexpected_failure: AtomicU64::new(0),
};

#[derive(Debug)]
pub struct BotShape {
    pub pure: &'static [u16],
    pub shared_mut: u8,
    pub shared_imm: u8,
    pub type_args: &'static [u8],
    pub gas_coin: bool,
}

fn base_gas_price(rgp: u64, multiplier: f64) -> u64 {
    (rgp as f64 * multiplier).round() as u64
}

fn gas_budget(gas_price: u64) -> u64 {
    gas_price.saturating_mul(GAS_BUDGET_UNITS).min(MAX_BUDGET)
}

fn uleb_len(mut v: usize) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

/// A BCS `vector<u8>` whose encoding is `len` bytes long, or the longest shorter one when no
/// content length encodes to exactly `len` bytes.
fn vector_pure(rng: &mut impl Rng, len: usize) -> Vec<u8> {
    let content = (0..len)
        .rev()
        .find(|l| uleb_len(*l) + l <= len)
        .unwrap_or(0);
    let bytes: Vec<u8> = (0..content).map(|_| rng.r#gen()).collect();
    bcs::to_bytes(&bytes).unwrap()
}

fn struct_type(address: ObjectID, module: &str, name: &str) -> TypeTag {
    TypeTag::Struct(Box::new(StructTag {
        address: address.into(),
        module: Identifier::new(module).unwrap(),
        name: Identifier::new(name).unwrap(),
        type_params: vec![],
    }))
}

#[derive(Clone, Copy)]
enum ObjectKind {
    Pool,
    Config,
}

/// Builds a PTB with the input, MoveCall and type-argument counts of `shape`. The last
/// MoveCall is `finish`, which aborts when `abort` is set.
pub fn build_bot_ptb(
    rng: &mut impl Rng,
    shape: &BotShape,
    packages: &[BotPackage],
    abort: bool,
) -> ProgrammableTransaction {
    let mut builder = ProgrammableTransactionBuilder::new();

    let bool_index = shape.pure.iter().position(|len| *len == 1);
    let mut call_pures = vec![];
    let mut abort_arg = None;
    for (i, len) in shape.pure.iter().enumerate() {
        let len = *len as usize;
        if Some(i) == bool_index {
            abort_arg = Some(builder.pure_bytes(bcs::to_bytes(&abort).unwrap(), true));
        } else if len == 8 {
            let arg = builder.pure_bytes(bcs::to_bytes(&rng.r#gen::<u64>()).unwrap(), true);
            call_pures.push((arg, true));
        } else {
            call_pures.push((builder.pure_bytes(vector_pure(rng, len), true), false));
        }
    }
    let abort_arg =
        abort_arg.unwrap_or_else(|| builder.pure_bytes(bcs::to_bytes(&abort).unwrap(), true));
    if call_pures.is_empty() {
        let arg = builder.pure_bytes(bcs::to_bytes(&rng.r#gen::<u64>()).unwrap(), true);
        call_pures.push((arg, true));
    }

    let num_calls = shape.type_args.len().max(1);
    let shared_mut = (shape.shared_mut as usize).max(1);
    let shared_imm = (shape.shared_imm as usize).max(1);
    let num_objects = shared_mut + shared_imm;
    let num_packages = packages.len().min(num_calls).min(num_objects).max(1);
    let chosen: Vec<&BotPackage> = packages.choose_multiple(rng, num_packages).collect();

    let mut available: BTreeMap<(usize, bool), Vec<(ObjectID, SequenceNumber)>> = BTreeMap::new();
    for (p, package) in chosen.iter().enumerate() {
        let mut pools = package.pools.clone();
        pools.shuffle(rng);
        available.insert((p, true), pools);
        let mut configs = package.configs.clone();
        configs.shuffle(rng);
        available.insert((p, false), configs);
    }
    let mut objects = vec![];
    for j in 0..num_objects {
        let p = j % num_packages;
        let is_pool = j < shared_mut;
        let Some((id, initial_shared_version)) = available.get_mut(&(p, is_pool)).unwrap().pop()
        else {
            continue;
        };
        let mutability = if is_pool {
            SharedObjectMutability::Mutable
        } else {
            SharedObjectMutability::Immutable
        };
        let arg = builder
            .obj(ObjectArg::SharedObject {
                id,
                initial_shared_version,
                mutability,
            })
            .unwrap();
        let kind = if is_pool {
            ObjectKind::Pool
        } else {
            ObjectKind::Config
        };
        objects.push((p, kind, arg));
    }

    let mut types: Vec<TypeTag> = chosen
        .iter()
        .flat_map(|package| {
            COIN_TYPES
                .iter()
                .map(|(module, name)| struct_type(package.id, module, name))
        })
        .collect();
    types.push(GAS::type_tag());

    for c in 0..num_calls {
        let num_type_args = shape.type_args.get(c).copied().unwrap_or(0) as usize;
        let type_arguments: Vec<TypeTag> = (0..num_type_args)
            .map(|_| types.choose(rng).unwrap().clone())
            .collect();
        let (p, kind, object_arg) = objects[c % objects.len()];
        let package = chosen[p].id;
        let (function, arguments) = if c + 1 == num_calls {
            (format!("finish{num_type_args}"), vec![abort_arg])
        } else {
            let (pure_arg, is_u64) = call_pures[c % call_pures.len()];
            let name = match (kind, is_u64) {
                (ObjectKind::Pool, true) => "touch",
                (ObjectKind::Pool, false) => "touch_v",
                (ObjectKind::Config, true) => "read",
                (ObjectKind::Config, false) => "read_v",
            };
            (format!("{name}{num_type_args}"), vec![object_arg, pure_arg])
        };
        builder.programmable_move_call(
            package,
            Identifier::new("pool").unwrap(),
            Identifier::new(function).unwrap(),
            type_arguments,
            arguments,
        );
    }
    builder.finish()
}

fn execution_status(effects: &ExecutionEffects) -> ExecutionStatus {
    match effects {
        ExecutionEffects::FinalizedTransactionEffects(effects, ..) => {
            effects.data().status().clone()
        }
        ExecutionEffects::ExecutedTransaction(txn) => txn.effects.status().clone(),
    }
}

#[derive(Debug)]
pub struct BotPtbPayload {
    packages: Arc<Vec<BotPackage>>,
    config: BotPtbConfig,
    sender: SuiAddress,
    keypair: Arc<AccountKeyPair>,
    gas: ObjectRef,
    chain_identifier: ChainIdentifier,
    system_state_observer: Arc<SystemStateObserver>,
    nonce: u32,
    used_gas_coin: bool,
    rng: SmallRng,
}

impl std::fmt::Display for BotPtbPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "bot_ptb")
    }
}

impl Payload for BotPtbPayload {
    fn make_new_payload(&mut self, effects: &ExecutionEffects) {
        if self.used_gas_coin
            && let Some(gas) = effects.updated_gas(self.gas.0)
        {
            self.gas = gas;
        }
        let stats = &BOT_PTB_STATS;
        match execution_status(effects) {
            ExecutionStatus::Success => {
                stats.success.fetch_add(1, Ordering::Relaxed);
            }
            ExecutionStatus::Failure(ExecutionFailure {
                error: ExecutionErrorKind::MoveAbort(_, ABORT_CODE),
                ..
            }) => {
                stats.aborted.fetch_add(1, Ordering::Relaxed);
                if effects.gas_used() > 0 {
                    stats.aborted_gas_charged.fetch_add(1, Ordering::Relaxed);
                }
            }
            _ if effects.is_cancelled() => {
                stats.cancelled.fetch_add(1, Ordering::Relaxed);
            }
            status => {
                stats.unexpected_failure.fetch_add(1, Ordering::Relaxed);
                error!(
                    "bot_ptb tx {} failed unexpectedly: {status:?}",
                    effects.digest()
                );
            }
        }
        let success = stats.success.load(Ordering::Relaxed);
        let aborted = stats.aborted.load(Ordering::Relaxed);
        if (success + aborted).is_multiple_of(1000) {
            info!(
                success,
                aborted,
                aborted_gas_charged = stats.aborted_gas_charged.load(Ordering::Relaxed),
                cancelled = stats.cancelled.load(Ordering::Relaxed),
                unexpected_failure = stats.unexpected_failure.load(Ordering::Relaxed),
                "bot_ptb outcomes"
            );
        }
    }

    fn make_transaction(&mut self) -> Transaction {
        let (rgp, epoch, address_balance_gas) = {
            let state = self.system_state_observer.state.borrow();
            let address_balance_gas = state
                .protocol_config
                .as_ref()
                .is_some_and(|cfg| cfg.enable_address_balance_gas_payments());
            (state.reference_gas_price, state.epoch, address_balance_gas)
        };
        let tip = if self.config.max_tip == 0 {
            0
        } else {
            self.rng.gen_range(0..self.config.max_tip)
        };
        let gas_price = base_gas_price(rgp, self.config.gas_price_multiplier) + tip;
        let shape = &SHAPES[self.rng.gen_range(0..SHAPES.len())];
        let abort = self.rng.gen_bool(self.config.abort_probability);
        let pt = build_bot_ptb(&mut self.rng, shape, &self.packages, abort);
        self.used_gas_coin = shape.gas_coin || !address_balance_gas;
        let data = if self.used_gas_coin {
            TransactionData::new_programmable(
                self.sender,
                vec![self.gas],
                pt,
                gas_budget(gas_price),
                gas_price,
            )
        } else {
            self.nonce = self.nonce.wrapping_add(1);
            TransactionData::new_programmable_with_address_balance_gas(
                self.sender,
                pt,
                gas_budget(gas_price),
                gas_price,
                self.chain_identifier,
                epoch,
                self.nonce,
            )
        };
        Transaction::from_data_and_signer(data, vec![self.keypair.as_ref()])
    }
}

#[derive(Debug)]
pub struct BotPtbWorkloadBuilder {
    config: BotPtbConfig,
    num_payloads: u64,
    rgp: u64,
}

impl BotPtbWorkloadBuilder {
    #[allow(clippy::too_many_arguments)]
    pub fn from(
        workload_weight: f32,
        target_qps: u64,
        num_workers: u64,
        in_flight_ratio: u64,
        config: BotPtbConfig,
        reference_gas_price: u64,
        duration: Interval,
        group: u32,
    ) -> Option<WorkloadBuilderInfo> {
        let target_qps = (workload_weight * target_qps as f32).ceil() as u64;
        let num_workers = (workload_weight * num_workers as f32).ceil() as u64;
        let max_ops = target_qps * in_flight_ratio;
        if max_ops == 0 || num_workers == 0 {
            return None;
        }
        let workload_params = WorkloadParams {
            group,
            target_qps,
            num_workers,
            max_ops,
            duration,
        };
        let workload_builder =
            Box::<dyn WorkloadBuilder<dyn Payload>>::from(Box::new(BotPtbWorkloadBuilder {
                config,
                num_payloads: max_ops,
                rgp: reference_gas_price,
            }));
        Some(WorkloadBuilderInfo {
            workload_params,
            workload_builder,
        })
    }

    fn max_budget(&self) -> u64 {
        gas_budget(base_gas_price(self.rgp, self.config.gas_price_multiplier) + self.config.max_tip)
    }
}

#[async_trait]
impl WorkloadBuilder<dyn Payload> for BotPtbWorkloadBuilder {
    async fn generate_coin_config_for_init(&self) -> Vec<GasCoinConfig> {
        let (address, keypair) = get_key_pair();
        vec![GasCoinConfig {
            amount: MAX_GAS_FOR_TESTING,
            address,
            keypair: Arc::new(keypair),
        }]
    }

    async fn generate_coin_config_for_payloads(&self) -> Vec<GasCoinConfig> {
        let amount = 2 * self.max_budget() * SEED_BUDGETS + ESTIMATED_COMPUTATION_COST;
        (0..self.num_payloads)
            .map(|_| {
                let (address, keypair) = get_key_pair::<AccountKeyPair>();
                GasCoinConfig {
                    amount,
                    address,
                    keypair: Arc::new(keypair),
                }
            })
            .collect()
    }

    async fn build(
        &self,
        init_gas: Vec<Gas>,
        payload_gas: Vec<Gas>,
    ) -> Box<dyn Workload<dyn Payload>> {
        Box::<dyn Workload<dyn Payload>>::from(Box::new(BotPtbWorkload {
            config: self.config.clone(),
            seed_amount: self.max_budget() * SEED_BUDGETS,
            init_gas,
            payload_gas,
            packages: vec![],
            chain_identifier: None,
        }))
    }
}

#[derive(Debug)]
pub struct BotPtbWorkload {
    config: BotPtbConfig,
    seed_amount: u64,
    init_gas: Vec<Gas>,
    payload_gas: Vec<Gas>,
    packages: Vec<BotPackage>,
    chain_identifier: Option<ChainIdentifier>,
}

async fn execute(
    proxy: &Arc<dyn ValidatorProxy + Sync + Send>,
    tx: Transaction,
    what: &str,
) -> ExecutionEffects {
    let effects = proxy
        .execute_transaction_block(tx)
        .await
        .unwrap_or_else(|e| panic!("bot_ptb {what} failed: {e}"));
    assert!(
        effects.is_ok(),
        "bot_ptb {what} failed: {}",
        effects.status()
    );
    effects
}

fn created_shared(effects: &ExecutionEffects) -> Vec<(ObjectID, SequenceNumber)> {
    effects
        .created()
        .into_iter()
        .filter_map(|(obj_ref, owner)| match owner {
            Owner::Shared {
                initial_shared_version,
            } => Some((obj_ref.0, initial_shared_version)),
            _ => None,
        })
        .collect()
}

impl BotPtbWorkload {
    async fn create_shared(
        &self,
        proxy: &Arc<dyn ValidatorProxy + Sync + Send>,
        gas: &mut Gas,
        gas_price: u64,
        package: ObjectID,
        function: &str,
        count: u64,
    ) -> Vec<(ObjectID, SequenceNumber)> {
        let mut builder = TestTransactionBuilder::new(gas.1, gas.0, gas_price);
        {
            let ptb = builder.ptb_builder_mut();
            let n = ptb.pure(count).unwrap();
            ptb.programmable_move_call(
                package,
                Identifier::new("pool").unwrap(),
                Identifier::new(function).unwrap(),
                vec![],
                vec![n],
            );
        }
        let tx = builder.build_and_sign(gas.2.as_ref());
        let effects = execute(proxy, tx, function).await;
        gas.0 = effects.gas_object().0;
        created_shared(&effects)
    }
}

#[async_trait]
impl Workload<dyn Payload> for BotPtbWorkload {
    async fn init(
        &mut self,
        execution_proxy: Arc<dyn ValidatorProxy + Sync + Send>,
        _fullnode_proxies: Vec<Arc<dyn ValidatorProxy + Sync + Send>>,
        system_state_observer: Arc<SystemStateObserver>,
    ) {
        if !self.packages.is_empty() {
            return;
        }
        self.chain_identifier = Some(execution_proxy.get_chain_identifier());
        let gas_price = system_state_observer.setup_gas_price();
        let mut path = crate::workloads::benchmark_move_base_dir();
        path.push("src/workloads/data/bot_ptb");
        let compiled = sui_move_build::BuildConfig::new_for_testing()
            .build_async(&path)
            .await
            .expect("bot_ptb package should build");
        let modules = compiled.get_package_bytes(false);
        let dependencies = compiled.get_dependency_storage_package_ids();

        let mut gas = self
            .init_gas
            .first()
            .cloned()
            .expect("bot_ptb needs an init gas coin");
        for i in 0..NUM_PACKAGES {
            let mut builder = TestTransactionBuilder::new(gas.1, gas.0, gas_price);
            {
                let ptb = builder.ptb_builder_mut();
                let cap = ptb.publish_upgradeable(modules.clone(), dependencies.clone());
                ptb.transfer_arg(gas.1, cap);
            }
            let tx = builder.build_and_sign(gas.2.as_ref());
            let effects = execute(&execution_proxy, tx, "publish").await;
            gas.0 = effects.gas_object().0;
            let id = effects
                .created()
                .into_iter()
                .find(|(_, owner)| matches!(owner, Owner::Immutable))
                .expect("publish creates a package")
                .0
                .0;
            let pools = self
                .create_shared(
                    &execution_proxy,
                    &mut gas,
                    gas_price,
                    id,
                    "create_pools",
                    self.config.num_pools,
                )
                .await;
            let configs = self
                .create_shared(
                    &execution_proxy,
                    &mut gas,
                    gas_price,
                    id,
                    "create_configs",
                    CONFIGS_PER_PACKAGE,
                )
                .await;
            info!(
                "bot_ptb package {i} {id}: {} pools, {} configs",
                pools.len(),
                configs.len()
            );
            self.packages.push(BotPackage { id, pools, configs });
        }

        let seed_amount = self.seed_amount;
        let futures = self.payload_gas.iter().map(|(gas, sender, keypair)| {
            let mut builder = TestTransactionBuilder::new(*sender, *gas, gas_price);
            {
                let ptb = builder.ptb_builder_mut();
                let amount = ptb.pure(seed_amount).unwrap();
                let Argument::Result(coin) =
                    ptb.command(Command::SplitCoins(Argument::GasCoin, vec![amount]))
                else {
                    unreachable!();
                };
                let balance = ptb.programmable_move_call(
                    SUI_FRAMEWORK_PACKAGE_ID,
                    Identifier::new("coin").unwrap(),
                    Identifier::new("into_balance").unwrap(),
                    vec![GAS::type_tag()],
                    vec![Argument::NestedResult(coin, 0)],
                );
                let recipient = ptb.pure(*sender).unwrap();
                ptb.programmable_move_call(
                    SUI_FRAMEWORK_PACKAGE_ID,
                    Identifier::new("balance").unwrap(),
                    Identifier::new("send_funds").unwrap(),
                    vec![GAS::type_tag()],
                    vec![balance, recipient],
                );
            }
            let tx = builder.build_and_sign(keypair.as_ref());
            let proxy = execution_proxy.clone();
            async move {
                execute(&proxy, tx, "address balance seed")
                    .await
                    .gas_object()
                    .0
            }
        });
        let seeded = join_all(futures).await;
        for (gas, new_ref) in self.payload_gas.iter_mut().zip_debug_eq(seeded) {
            gas.0 = new_ref;
        }
        info!(
            "bot_ptb seeded {} address balances with {seed_amount} MIST each",
            self.payload_gas.len()
        );
    }

    async fn make_test_payloads(
        &self,
        _execution_proxy: Arc<dyn ValidatorProxy + Sync + Send>,
        _fullnode_proxies: Vec<Arc<dyn ValidatorProxy + Sync + Send>>,
        system_state_observer: Arc<SystemStateObserver>,
    ) -> Vec<Box<dyn Payload>> {
        let packages = Arc::new(self.packages.clone());
        let chain_identifier = self.chain_identifier.unwrap();
        self.payload_gas
            .iter()
            .map(|(gas, sender, keypair)| {
                Box::new(BotPtbPayload {
                    packages: packages.clone(),
                    config: self.config.clone(),
                    sender: *sender,
                    keypair: keypair.clone(),
                    gas: *gas,
                    chain_identifier,
                    system_state_observer: system_state_observer.clone(),
                    nonce: 0,
                    used_gas_coin: false,
                    rng: SmallRng::from_entropy(),
                }) as Box<dyn Payload>
            })
            .collect()
    }

    fn name(&self) -> &str {
        "BotPtb"
    }
}

const SHAPES: &[BotShape] = &[
    BotShape {
        pure: &[1, 1, 32, 8, 32, 8, 294, 1945, 32, 32, 32, 32, 32, 32],
        shared_mut: 17,
        shared_imm: 4,
        type_args: &[0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 2],
        gas_coin: true,
    },
    BotShape {
        pure: &[33, 17, 17, 8, 33, 17, 17, 8, 1, 1],
        shared_mut: 4,
        shared_imm: 2,
        type_args: &[2, 0],
        gas_coin: true,
    },
    BotShape {
        pure: &[8, 8, 8, 32],
        shared_mut: 9,
        shared_imm: 3,
        type_args: &[2, 1, 6, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[
            1, 32, 32, 8, 1, 294, 961, 32, 440, 32, 32, 32, 32, 32, 8, 1, 1, 32, 1, 1, 16, 32, 8,
            8, 32,
        ],
        shared_mut: 15,
        shared_imm: 7,
        type_args: &[
            0, 0, 0, 0, 1, 0, 0, 1, 1, 0, 0, 0, 0, 0, 1, 1, 2, 1, 1, 0, 1, 1, 2, 2, 1, 1, 2, 1, 1,
            1, 1,
        ],
        gas_coin: true,
    },
    BotShape {
        pure: &[8, 8, 16, 8],
        shared_mut: 2,
        shared_imm: 2,
        type_args: &[2],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8, 32],
        shared_mut: 4,
        shared_imm: 2,
        type_args: &[2, 2, 0, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8, 32],
        shared_mut: 3,
        shared_imm: 3,
        type_args: &[2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8, 32, 8, 32, 8, 294, 633, 294, 593, 8],
        shared_mut: 7,
        shared_imm: 2,
        type_args: &[0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 1, 1, 1, 2],
        gas_coin: true,
    },
    BotShape {
        pure: &[8, 8, 32],
        shared_mut: 3,
        shared_imm: 4,
        type_args: &[2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[
            1, 1, 32, 8, 32, 8, 294, 633, 294, 633, 294, 633, 294, 633, 294, 633, 294, 593, 32, 32,
            32, 32, 32, 32, 32,
        ],
        shared_mut: 18,
        shared_imm: 4,
        type_args: &[
            0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0,
            0, 0, 0, 0, 2,
        ],
        gas_coin: true,
    },
    BotShape {
        pure: &[8, 8, 16, 8],
        shared_mut: 2,
        shared_imm: 2,
        type_args: &[2],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8, 8, 16, 1, 32, 8],
        shared_mut: 2,
        shared_imm: 2,
        type_args: &[1, 3, 1, 1],
        gas_coin: true,
    },
    BotShape {
        pure: &[8, 8, 16, 8],
        shared_mut: 2,
        shared_imm: 2,
        type_args: &[2],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 16, 16, 1, 32],
        shared_mut: 4,
        shared_imm: 3,
        type_args: &[2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 6,
        shared_imm: 2,
        type_args: &[3, 2, 3, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 6,
        shared_imm: 3,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 1, 1, 16, 32],
        shared_mut: 4,
        shared_imm: 2,
        type_args: &[2, 1, 2, 1, 1, 1, 1, 2, 2],
        gas_coin: false,
    },
    BotShape {
        pure: &[
            8, 8, 32, 8, 1, 1, 16, 8, 16, 1, 32, 8, 1, 1, 8, 16, 8, 1, 1, 16, 1, 1, 16, 1, 1, 8,
            16, 8, 1, 1, 16, 1, 1, 8, 16, 1, 1, 1, 1, 16, 8, 1, 1, 16, 1, 1, 16, 1, 1, 16, 8, 8, 1,
            1, 16, 1, 1, 16, 1, 1, 16, 1, 1, 16, 8, 8, 8, 1, 1, 16, 1, 1, 16, 1, 1, 16, 1, 1, 1, 1,
            16, 8, 1, 1, 16, 1, 1, 16, 1, 1, 8, 16, 8, 1, 1, 16, 8, 1, 1, 8, 16, 8, 1, 1, 16, 1, 1,
            8, 16, 8, 32, 32,
        ],
        shared_mut: 25,
        shared_imm: 9,
        type_args: &[
            1, 1, 1, 1, 2, 2, 3, 1, 2, 1, 2, 1, 3, 3, 1, 1, 3, 1, 1, 3, 4, 2, 2, 3, 1, 2, 1, 2, 1,
            3, 3, 1, 2, 1, 2, 1, 3, 4, 2, 2, 3, 1, 2, 1, 2, 1, 3, 4, 1, 1, 3, 1, 1, 2, 2, 3, 1, 3,
            1, 2, 1, 2, 1, 3, 2, 2, 3, 1, 2, 1, 2, 1, 3, 3, 1, 2, 1, 2, 1, 3, 3, 1, 2, 1, 2, 1, 3,
            3, 1, 2, 1, 3, 2, 2, 3, 1, 2, 1, 2, 1, 3, 3, 1, 2, 1, 2, 1, 3, 3, 1, 2, 1, 2, 1, 3, 4,
            2, 2, 3, 1, 1, 2, 1, 3, 2, 2, 3, 1, 2, 1, 2, 1, 3, 3, 1, 2, 1, 2, 1, 3, 4, 1, 1, 3, 1,
            1, 2, 2, 3, 1, 3, 1, 2, 1, 2, 1, 3, 2, 2, 3, 1, 2, 1, 2, 1, 3, 3, 1, 2, 1, 2, 1, 3, 4,
            2, 2, 3, 1, 2, 1, 2, 1, 3, 3, 1, 1, 2, 1, 3, 4, 2, 2, 3, 1, 2, 1, 2, 1, 3, 4, 3, 1, 2,
            1, 3, 2, 2, 1, 1, 1, 1, 1, 1,
        ],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8],
        shared_mut: 4,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 1, 16, 1, 16, 8, 16, 8, 16, 8, 16, 8, 8, 32],
        shared_mut: 4,
        shared_imm: 3,
        type_args: &[2, 2, 2, 2, 1, 1, 2, 1, 1, 2, 1, 1, 2, 1, 2, 1, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 1, 1, 8, 16, 32],
        shared_mut: 7,
        shared_imm: 2,
        type_args: &[2, 1, 1, 1, 2, 1, 1, 1, 2, 2, 2],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 1, 1, 16, 8, 32, 8],
        shared_mut: 7,
        shared_imm: 3,
        type_args: &[2, 2, 1, 2, 1, 1, 2, 1, 1, 1, 3, 1, 2],
        gas_coin: true,
    },
    BotShape {
        pure: &[16, 1, 1, 16, 32, 8, 16, 32],
        shared_mut: 6,
        shared_imm: 5,
        type_args: &[
            3, 1, 1, 3, 1, 1, 1, 3, 1, 3, 1, 1, 2, 1, 1, 1, 2, 1, 1, 2, 1, 3, 1,
        ],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8, 16, 1, 8, 32],
        shared_mut: 5,
        shared_imm: 2,
        type_args: &[2, 2, 3, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 5,
        shared_imm: 4,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 1, 8, 16, 8, 32],
        shared_mut: 2,
        shared_imm: 3,
        type_args: &[2, 2, 2, 2, 1, 1, 1, 1, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8, 32],
        shared_mut: 3,
        shared_imm: 1,
        type_args: &[2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 4,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 4,
        shared_imm: 3,
        type_args: &[3, 2, 3, 3, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 1, 1, 8, 8, 16, 8, 8],
        shared_mut: 2,
        shared_imm: 2,
        type_args: &[1, 1, 1, 1, 2, 1, 1, 1, 0, 1, 1],
        gas_coin: true,
    },
    BotShape {
        pure: &[8, 8, 32],
        shared_mut: 3,
        shared_imm: 3,
        type_args: &[2, 2, 3, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 1, 16, 16, 16, 8, 32, 8, 1, 8, 8, 16, 8, 16, 8, 8],
        shared_mut: 5,
        shared_imm: 4,
        type_args: &[2, 3, 2, 2, 1, 2, 0, 1, 2, 3, 1, 1, 2, 1, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8, 16, 1, 32, 8],
        shared_mut: 5,
        shared_imm: 3,
        type_args: &[2, 1, 3, 1, 2, 2, 2],
        gas_coin: true,
    },
    BotShape {
        pure: &[8, 8],
        shared_mut: 7,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 3,
        type_args: &[3, 2, 3, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 1, 32],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 16, 8, 16, 1, 32, 8, 8, 1, 1, 16, 8, 32],
        shared_mut: 3,
        shared_imm: 4,
        type_args: &[3, 0, 1, 2, 0, 1, 1, 1, 3, 1, 2, 1, 1, 2, 1, 1, 2, 1, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 2,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 1, 16, 8, 32, 8, 8, 8, 16, 8, 8, 8],
        shared_mut: 5,
        shared_imm: 2,
        type_args: &[3, 2, 1, 2, 0, 1, 2, 1, 2, 0, 1, 2, 3, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 6,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8, 1, 1, 16, 16, 32],
        shared_mut: 5,
        shared_imm: 2,
        type_args: &[
            2, 1, 2, 1, 1, 2, 1, 1, 2, 1, 2, 1, 1, 2, 1, 2, 1, 1, 2, 1, 2, 1,
        ],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 1, 16, 16, 1, 16, 8, 16, 32, 8, 16, 8, 8, 8],
        shared_mut: 2,
        shared_imm: 3,
        type_args: &[2, 2, 3, 2, 3, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 1, 8, 16, 1, 8, 32],
        shared_mut: 3,
        shared_imm: 5,
        type_args: &[2, 2, 2, 2, 1, 2, 1, 2, 1, 1, 1, 1, 1, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 3,
        type_args: &[3, 2, 3, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 1, 16, 16, 1, 8, 32, 8, 8, 8, 16, 16, 8, 8],
        shared_mut: 5,
        shared_imm: 4,
        type_args: &[2, 2, 2, 2, 1, 2, 0, 1, 2, 1, 1, 2, 1, 1, 2, 2, 1, 2, 1, 0],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 5,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 1, 32],
        shared_mut: 6,
        shared_imm: 2,
        type_args: &[2, 2, 1, 2, 2, 2],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 3,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 1, 1, 16, 8, 16, 32],
        shared_mut: 6,
        shared_imm: 3,
        type_args: &[
            2, 1, 1, 1, 3, 1, 1, 1, 3, 1, 3, 1, 1, 1, 1, 2, 1, 1, 2, 1, 2, 1, 1, 2, 1, 2, 1, 1, 2,
            1,
        ],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8, 32],
        shared_mut: 4,
        shared_imm: 3,
        type_args: &[2, 3, 2, 3, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 3,
        type_args: &[3, 2, 3, 3, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 4,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8, 32],
        shared_mut: 4,
        shared_imm: 4,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 3,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8],
        shared_mut: 4,
        shared_imm: 4,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 8],
        shared_mut: 2,
        shared_imm: 3,
        type_args: &[2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 4,
        shared_imm: 3,
        type_args: &[2, 2, 2, 2, 3, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 2,
        shared_imm: 3,
        type_args: &[3, 2, 3, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 1, 16, 8, 16, 32, 8, 8, 8, 8],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2, 1, 2, 0, 1, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 1, 1, 16, 8, 1, 1, 16, 8, 32],
        shared_mut: 2,
        shared_imm: 3,
        type_args: &[2, 0, 1, 1, 1, 1, 2, 1, 1, 2, 1, 1, 1, 2, 1, 1, 2, 1, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[32, 1, 8, 8],
        shared_mut: 3,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 1, 32],
        shared_mut: 4,
        shared_imm: 2,
        type_args: &[2, 2, 2, 2],
        gas_coin: false,
    },
    BotShape {
        pure: &[8, 1, 1, 16, 8, 32, 8, 32],
        shared_mut: 6,
        shared_imm: 6,
        type_args: &[2, 1, 1, 3, 1, 1, 2, 1, 1, 2, 1, 1, 3, 1, 2, 1, 1, 2, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 16, 16, 1, 1, 16, 8, 1, 1, 16, 8, 8, 16, 1, 32, 8, 32],
        shared_mut: 3,
        shared_imm: 3,
        type_args: &[
            2, 0, 1, 2, 0, 1, 3, 0, 1, 1, 1, 1, 2, 1, 1, 2, 1, 1, 1, 2, 1, 1, 2, 1, 1, 3, 1, 1,
        ],
        gas_coin: false,
    },
    BotShape {
        pure: &[16, 1, 16, 16, 1, 16, 16, 32, 8, 16, 16],
        shared_mut: 3,
        shared_imm: 3,
        type_args: &[3, 2, 2, 3, 2, 1, 2, 1, 2, 1, 1, 2, 1, 2, 1, 1, 1, 1, 3, 1],
        gas_coin: false,
    },
    BotShape {
        pure: &[1, 8, 16, 32],
        shared_mut: 5,
        shared_imm: 2,
        type_args: &[2, 1, 1, 2, 2, 1, 1, 2],
        gas_coin: false,
    },
    BotShape {
        pure: &[1, 8, 16, 32],
        shared_mut: 6,
        shared_imm: 2,
        type_args: &[2, 1, 1, 3, 2, 1, 1, 2],
        gas_coin: false,
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use sui_protocol_config::ProtocolConfig;
    use sui_types::transaction::TransactionDataAPI;

    fn fake_packages() -> Vec<BotPackage> {
        let shared = |n: u64| {
            (0..n)
                .map(|_| (ObjectID::random(), SequenceNumber::from_u64(7)))
                .collect()
        };
        (0..NUM_PACKAGES)
            .map(|_| BotPackage {
                id: ObjectID::random(),
                pools: shared(BotPtbConfig::default().num_pools),
                configs: shared(CONFIGS_PER_PACKAGE),
            })
            .collect()
    }

    #[derive(Default)]
    struct Counts {
        inputs: Vec<usize>,
        pure: Vec<usize>,
        shared_mut: Vec<usize>,
        shared_imm: Vec<usize>,
        calls: Vec<usize>,
        type_args: Vec<usize>,
        call_packages: Vec<usize>,
        all_packages: Vec<usize>,
        bytes: Vec<usize>,
    }

    fn summary(v: &[usize]) -> String {
        let mut v = v.to_vec();
        v.sort();
        let mean = v.iter().sum::<usize>() as f64 / v.len() as f64;
        format!(
            "p50 {:>4}  p90 {:>4}  mean {:>7.1}",
            v[v.len() / 2],
            v[v.len() * 9 / 10],
            mean
        )
    }

    #[test]
    fn vector_pure_has_requested_length() {
        let mut rng = SmallRng::seed_from_u64(1);
        for len in 1..20_000 {
            let bytes = vector_pure(&mut rng, len);
            assert!(bytes.len() == len || bytes.len() + 1 == len, "{len}");
            bcs::from_bytes::<Vec<u8>>(&bytes).unwrap();
        }
        for shape in SHAPES {
            for len in shape.pure {
                assert_eq!(vector_pure(&mut rng, *len as usize).len(), *len as usize);
            }
        }
    }

    #[test]
    fn built_transactions_match_mainnet_shape() {
        telemetry_subscribers::init_for_testing();
        let mut rng = SmallRng::seed_from_u64(42);
        let packages = fake_packages();
        let protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();
        let (sender, keypair) = get_key_pair::<AccountKeyPair>();
        let mut built = Counts::default();
        let mut aborts = 0;
        for i in 0..1000 {
            let shape = &SHAPES[rng.gen_range(0..SHAPES.len())];
            let abort = rng.gen_bool(0.85);
            aborts += abort as usize;
            let pt = build_bot_ptb(&mut rng, shape, &packages, abort);

            let num_type_args: usize = shape.type_args.iter().map(|t| *t as usize).sum();
            assert_eq!(pt.commands.len(), shape.type_args.len());
            let mut call_packages = BTreeSet::new();
            let mut all_packages = BTreeSet::new();
            let mut type_args = 0;
            for command in &pt.commands {
                let Command::MoveCall(call) = command else {
                    panic!("only MoveCalls expected");
                };
                call_packages.insert(call.package);
                all_packages.insert(call.package);
                type_args += call.type_arguments.len();
                for ty in &call.type_arguments {
                    let sui_types::type_input::TypeInput::Struct(s) = ty else {
                        panic!("flat struct type args expected");
                    };
                    assert!(s.type_params.is_empty());
                    all_packages.insert(ObjectID::from(s.address));
                }
            }
            assert_eq!(type_args, num_type_args);
            let pure = pt
                .inputs
                .iter()
                .filter(|i| matches!(i, sui_types::transaction::CallArg::Pure(_)))
                .count();
            let shared = |m: SharedObjectMutability| {
                pt.inputs
                    .iter()
                    .filter(|i| {
                        matches!(i, sui_types::transaction::CallArg::Object(ObjectArg::SharedObject { mutability, .. }) if *mutability == m)
                    })
                    .count()
            };
            let shared_mut = shared(SharedObjectMutability::Mutable);
            let shared_imm = shared(SharedObjectMutability::Immutable);
            assert_eq!(shared_mut, shape.shared_mut as usize);
            assert_eq!(shared_imm, shape.shared_imm as usize);
            let extra_bool = !shape.pure.contains(&1) as usize;
            assert_eq!(pure, shape.pure.len() + extra_bool);

            let data = TransactionData::new_programmable_with_address_balance_gas(
                sender,
                pt.clone(),
                gas_budget(10_000),
                10_000,
                ChainIdentifier::default(),
                0,
                i,
            );
            data.kind().validity_check(&protocol_config).unwrap();
            let data_bytes = bcs::to_bytes(&data).unwrap().len();
            Transaction::from_data_and_signer(data, vec![&keypair]);

            built.inputs.push(pt.inputs.len());
            built.pure.push(pure);
            built.shared_mut.push(shared_mut);
            built.shared_imm.push(shared_imm);
            built.calls.push(pt.commands.len());
            built.type_args.push(type_args);
            built.call_packages.push(call_packages.len());
            built.all_packages.push(all_packages.len());
            built.bytes.push(data_bytes);
        }

        let real = |f: &dyn Fn(&BotShape) -> usize| SHAPES.iter().map(f).collect::<Vec<_>>();
        let rows: Vec<(&str, Vec<usize>, Vec<usize>, &str)> = vec![
            (
                "inputs",
                built.inputs.clone(),
                real(&|s| s.pure.len() + s.shared_mut as usize + s.shared_imm as usize),
                "11 / 21 / 15.5",
            ),
            (
                "pure",
                built.pure.clone(),
                real(&|s| s.pure.len()),
                "4 / 14 / 7.8",
            ),
            (
                "shared mut",
                built.shared_mut.clone(),
                real(&|s| s.shared_mut as usize),
                "4 / 7",
            ),
            (
                "shared imm",
                built.shared_imm.clone(),
                real(&|s| s.shared_imm as usize),
                "3 / 4",
            ),
            (
                "MoveCalls",
                built.calls.clone(),
                real(&|s| s.type_args.len()),
                "6 / 20 / 12.2",
            ),
            (
                "type args",
                built.type_args.clone(),
                real(&|s| s.type_args.iter().map(|t| *t as usize).sum()),
                "11 / 28 / 19.2",
            ),
            ("call pkgs", built.call_packages.clone(), vec![], "5 / 10"),
            ("all pkgs", built.all_packages.clone(), vec![], ""),
            (
                "data bytes",
                built.bytes.clone(),
                vec![],
                "1393 / 3847 / 2343",
            ),
        ];
        for (name, built, real, target) in rows {
            let real = if real.is_empty() {
                String::new()
            } else {
                summary(&real)
            };
            info!(
                "{name:<11} built {}  | 75 real {real:<34} | target {target}",
                summary(&built)
            );
        }
        info!("abort fraction {:.3}", aborts as f64 / 1000.0);
    }
}
