// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::bank::BenchmarkBank;
use crate::options::Opts;
use crate::util::get_ed25519_keypair_from_keystore;
use crate::{BenchmarkProxyMetrics, FullNodeProxy, LocalValidatorAggregatorProxy, ValidatorProxy};
use anyhow::{Context, Result, anyhow, bail};
use prometheus::Registry;
use rand::seq::SliceRandom;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;
use sui_types::base_types::ObjectID;
use sui_types::object::Owner;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::transaction::{Argument, Command, ObjectArg, TransactionData};
use tokio::runtime::Builder;
use tokio::sync::{Barrier, oneshot};
use tracing::{info, warn};

pub struct BenchmarkSetup {
    pub server_handle: JoinHandle<()>,
    pub shutdown_notifier: oneshot::Sender<()>,
    pub bank: BenchmarkBank,
    pub execution_proxies: Vec<Arc<dyn ValidatorProxy + Send + Sync>>,
    pub fullnode_proxies: Vec<Arc<dyn ValidatorProxy + Send + Sync>>,
}

impl BenchmarkSetup {
    pub async fn new(
        barrier: Arc<Barrier>,
        registry: &Registry,
        opts: &Opts,
    ) -> Result<BenchmarkSetup> {
        info!("Running benchmark setup ..");
        let (sender, recv) = tokio::sync::oneshot::channel::<()>();
        let join_handle = std::thread::spawn(move || {
            Builder::new_multi_thread()
                .build()
                .unwrap()
                .block_on(async move {
                    barrier.wait().await;
                    recv.await.expect("Unable to wait for terminate signal");
                });
        });

        let genesis = sui_config::node::Genesis::new_from_file(&opts.genesis_blob_path);
        let genesis = genesis.genesis()?;

        let fullnode_rpc_urls = opts.fullnode_rpc_addresses.clone();
        info!("List of fullnode rpc urls: {:?}", fullnode_rpc_urls);

        if fullnode_rpc_urls.is_empty() {
            bail!("fullnode RPC url is required");
        }

        // Create metrics to share across all proxies
        let metrics = BenchmarkProxyMetrics::new(registry);

        // Always create fullnode proxies for RPC reads
        let mut fullnode_proxies: Vec<Arc<dyn ValidatorProxy + Send + Sync>> = vec![];
        for fullnode_rpc_url in fullnode_rpc_urls.iter() {
            info!("Creating FullNodeProxy: {:?}", fullnode_rpc_url);
            let wait_deadline = opts
                .wait_for_fullnode
                .map(|wait| std::time::Instant::now() + wait);
            let mut waited = false;
            let proxy = loop {
                match FullNodeProxy::from_url(fullnode_rpc_url, &genesis.committee(), &metrics)
                    .await
                {
                    Ok(proxy) => break proxy,
                    Err(e) if wait_deadline.is_some_and(|d| std::time::Instant::now() < d) => {
                        // stress's default log level shows only the first
                        if waited {
                            info!("Waiting for fullnode {fullnode_rpc_url}: {e}");
                        } else {
                            warn!("Waiting for fullnode {fullnode_rpc_url}: {e}");
                            waited = true;
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                    Err(e) if waited => {
                        return Err(e.context(format!(
                            "fullnode {fullnode_rpc_url} did not answer within --wait-for-fullnode"
                        )));
                    }
                    Err(e) => return Err(e),
                }
            };
            fullnode_proxies.push(Arc::new(proxy));
        }

        // Create execution proxies - either fullnode proxies or validator proxies
        let execution_proxies: Vec<Arc<dyn ValidatorProxy + Send + Sync>> =
            if opts.use_fullnode_for_execution {
                info!("Using FullNodeProxy for execution");
                fullnode_proxies.clone()
            } else {
                info!("Using LocalValidatorAggregatorProxy for execution");
                let reconfig_fullnode_rpc_url =
                    // Only need to use one full node for reconfiguration.
                    fullnode_rpc_urls.choose(&mut rand::thread_rng()).context(
                        "Failed to get fullnode-rpc-url which is required for reconfiguration",
                    )?;
                vec![Arc::new(
                    LocalValidatorAggregatorProxy::from_genesis(
                        genesis,
                        reconfig_fullnode_rpc_url,
                        &metrics,
                    )
                    .await,
                )]
            };

        let execution_proxy = execution_proxies
            .choose(&mut rand::thread_rng())
            .context("Failed to get execution proxy for reconfiguration")?;
        info!(
            "Reconfiguration - Reconfiguration to epoch {} is done",
            execution_proxy.get_current_epoch(),
        );

        let primary_gas_owner_addr = ObjectID::from_hex_literal(&opts.primary_gas_owner_id)?;
        let keystore_path = Some(&opts.keystore_path)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                anyhow!(format!(
                    "Failed to find keypair at path: {}",
                    opts.keystore_path
                ))
            })?;

        let current_gas = if opts.use_fullnode_for_execution {
            // Go through fullnode to get the current gas object.
            let gas_objects = execution_proxy
                .get_owned_objects(primary_gas_owner_addr.into())
                .await?;

            let (_, primary_gas_obj) = gas_objects
                .iter()
                .max_by_key(|(balance, _)| balance)
                .context(
                    "Failed to choose the gas object with the largest amount of gas".to_string(),
                )?;

            let primary_gas_account = primary_gas_obj.owner.get_owner_address()?;
            let keypair = Arc::new(get_ed25519_keypair_from_keystore(
                keystore_path,
                &primary_gas_account,
            )?);

            // Merge all owned gas coins into a single coin to prevent
            // fragmentation exhaustion during long-running benchmark sessions.
            // Without this, batch payment mode splits coins progressively
            // until individual fragments drop below the gas budget threshold.
            if gas_objects.len() > 1 {
                let total_balance: u64 = gas_objects.iter().map(|(bal, _)| bal).sum();
                info!(
                    "Merging {} gas coins (total balance: {}) into one...",
                    gas_objects.len(),
                    total_balance,
                );

                let mut primary_ref = primary_gas_obj.compute_object_reference();
                let coins_to_merge: Vec<_> = gas_objects
                    .iter()
                    .filter(|(_, obj)| obj.id() != primary_gas_obj.id())
                    .map(|(_, obj)| obj.compute_object_reference())
                    .collect();

                let system_state = execution_proxy.get_latest_system_state_object().await?;
                let gas_price = crate::system_state_observer::setup_gas_price(
                    system_state.reference_gas_price,
                    opts.setup_gas_price_multiplier,
                );

                // Batch merges to stay within the max_arguments protocol
                // limit (512). Each batch merges up to 500 coins into the
                // gas coin, then re-fetches the updated gas object ref.
                const MERGE_BATCH_SIZE: usize = 500;
                for batch in coins_to_merge.chunks(MERGE_BATCH_SIZE) {
                    let mut builder = ProgrammableTransactionBuilder::new();
                    let coin_args: Vec<_> = batch
                        .iter()
                        .map(|coin| builder.obj(ObjectArg::ImmOrOwnedObject(*coin)).unwrap())
                        .collect();
                    builder.command(Command::MergeCoins(Argument::GasCoin, coin_args));
                    let pt = builder.finish();

                    let data = TransactionData::new_programmable(
                        primary_gas_account,
                        vec![primary_ref],
                        pt,
                        50 * sui_types::gas_coin::MIST_PER_SUI,
                        gas_price,
                    );

                    let tx = sui_types::transaction::Transaction::from_data_and_signer(
                        data,
                        vec![&*keypair],
                    );
                    let effects = execution_proxy.execute_transaction_block(tx).await;
                    let effects = effects?;
                    primary_ref = effects.gas_object().0;
                }

                info!(
                    "Merged {} coins into {}: total balance = {}",
                    gas_objects.len(),
                    primary_ref.0,
                    total_balance,
                );

                (primary_ref, primary_gas_account, keypair)
            } else {
                let (balance, _) = &gas_objects[0];
                info!(
                    "Using primary gas id: {} with balance of {balance}",
                    primary_gas_obj.id()
                );
                (
                    primary_gas_obj.compute_object_reference(),
                    primary_gas_account,
                    keypair,
                )
            }
        } else {
            // Go through local proxy to get the current gas object.
            let mut genesis_gas_objects = Vec::new();

            for obj in genesis.objects().iter() {
                let owner = &obj.owner;
                if let Owner::AddressOwner(addr) = owner
                    && *addr == primary_gas_owner_addr.into()
                {
                    genesis_gas_objects.push(obj.clone());
                }
            }

            let genesis_gas_obj = genesis_gas_objects
                .choose(&mut rand::thread_rng())
                .context("Failed to choose a random primary gas")?
                .clone();

            let current_gas_object = execution_proxy.get_object(genesis_gas_obj.id()).await?;
            let current_gas_account = current_gas_object.owner.get_owner_address()?;

            let keypair = Arc::new(get_ed25519_keypair_from_keystore(
                keystore_path,
                &current_gas_account,
            )?);

            info!("Using primary gas obj: {}", current_gas_object.id());

            (
                current_gas_object.compute_object_reference(),
                current_gas_account,
                keypair,
            )
        };

        Ok(BenchmarkSetup {
            server_handle: join_handle,
            shutdown_notifier: sender,
            bank: BenchmarkBank::new(
                execution_proxy.clone(),
                fullnode_proxies.clone(),
                current_gas,
            ),
            execution_proxies,
            fullnode_proxies,
        })
    }
}
