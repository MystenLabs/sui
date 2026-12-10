// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! A `Simulacrum` of Sui.
//!
//! The word simulacrum is latin for "likeness, semblance", it is also a spell in D&D which creates
//! a copy of a creature which then follows the player's commands and wishes. As such this crate
//! provides the [`Simulacrum`] type which is a implementation or instantiation of a sui
//! blockchain, one which doesn't do anything unless acted upon.
//!
//! [`Simulacrum`]: crate::Simulacrum

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use fastcrypto::traits::Signer;
use prost::Message;
use rand::rngs::OsRng;
use sui_config::verifier_signing_config::VerifierSigningConfig;
use sui_config::{genesis, transaction_deny_config::TransactionDenyConfig};
use sui_framework_snapshot::load_bytecode_snapshot;
use sui_protocol_config::{ProtocolConfig, ProtocolVersion};
use sui_rpc::field::{FieldMask, FieldMaskUtil};
use sui_rpc::merge::Merge;
use sui_rpc::proto::sui::rpc;
use sui_swarm_config::genesis_config::AccountConfig;
use sui_swarm_config::network_config::NetworkConfig;
use sui_swarm_config::network_config_builder::ConfigBuilder;
use sui_types::base_types::{AuthorityName, ObjectID, ObjectRef, SequenceNumber, VersionNumber};
use sui_types::crypto::{AccountKeyPair, AuthoritySignature, get_account_key_pair};
use sui_types::digests::{ChainIdentifier, ConsensusCommitDigest};
use sui_types::effects::TransactionEffectsAPI;
use sui_types::messages_consensus::ConsensusDeterminedVersionAssignments;
use sui_types::object::{Object, Owner};
use sui_types::storage::ObjectKey;
use sui_types::storage::{
    BackingPackageStore, ObjectStore, PackageObject, ReadStore, RpcStateReader,
    RuntimeObjectResolver,
};
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemState;
use sui_types::transaction::EndOfEpochTransactionKind;
use sui_types::{
    SUI_ACCUMULATOR_ROOT_OBJECT_ID,
    base_types::{EpochId, SuiAddress},
    committee::Committee,
    effects::TransactionEffects,
    error::{ExecutionError, SuiResult},
    gas_coin::MIST_PER_SUI,
    inner_temporary_store::InnerTemporaryStore,
    messages_checkpoint::{EndOfEpochData, VerifiedCheckpoint},
    signature::VerifyParams,
    transaction::{Transaction, VerifiedTransaction},
};

pub use self::epoch_state::EpochState;
pub use self::store::SimulatorStore;
pub use self::store::in_mem_store::InMemoryStore;
use self::store::in_mem_store::KeyStore;
use sui_core::mock_checkpoint_builder::{MockCheckpointBuilder, ValidatorKeypairProvider};
use sui_types::messages_checkpoint::{CheckpointContents, CheckpointSequenceNumber};
use sui_types::sui_system_state::SuiSystemState;
use sui_types::transaction_executor::SimulateTransactionResult;
pub use sui_types::transaction_executor::TransactionChecks;
use sui_types::{
    gas_coin::GasCoin,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{GasData, TransactionData, TransactionKind},
};

/// Configuration for advancing epochs in the Simulacrum.
///
/// Controls which special end-of-epoch transactions are created during epoch transitions.
#[derive(Debug, Clone, Default)]
pub struct AdvanceEpochConfig {
    /// Controls whether a `RandomStateCreate` end-of-epoch transaction is included
    /// (to initialise on-chain randomness for the first time).
    pub create_random_state: bool,
    /// Controls whether to create authenticator state.
    pub create_authenticator_state: bool,
    /// Controls whether to expire authenticator state.
    pub create_authenticator_state_expire: bool,
    /// Controls whether to create deny list state.
    pub create_deny_list_state: bool,
    /// Controls whether to create bridge state.
    pub create_bridge_state: bool,
    /// Controls whether to create bridge committee.
    pub create_bridge_committee: bool,
    /// When specified, loads system packages from a framework snapshot for the given
    /// protocol version and includes them in the epoch change transaction.
    /// This provides test stability as snapshot packages don't change when the framework is updated.
    /// If None, no system packages are included in the epoch change transaction.
    pub system_packages_snapshot: Option<u64>,
}

mod epoch_state;
pub mod store;

/// A `Simulacrum` of Sui.
///
/// This type represents a simulated instantiation of a Sui blockchain that needs to be driven
/// manually, that is time doesn't advance and checkpoints are not formed unless explicitly
/// requested.
///
/// See [module level][mod] documentation for more details.
///
/// [mod]: index.html
pub struct Simulacrum<R = OsRng, Store: SimulatorStore = InMemoryStore> {
    rng: R,
    keystore: KeyStore,
    #[allow(unused)]
    genesis: genesis::Genesis,
    store: Store,
    checkpoint_builder: MockCheckpointBuilder,

    // Epoch specific data
    epoch_state: EpochState,

    // Other
    deny_config: TransactionDenyConfig,
    data_ingestion_path: Option<PathBuf>,
    verifier_signing_config: VerifierSigningConfig,
}

impl Simulacrum {
    /// Create a new, random Simulacrum instance using an `OsRng` as the source of randomness.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self::new_with_rng(OsRng)
    }
}

impl<R> Simulacrum<R>
where
    R: rand::RngCore + rand::CryptoRng,
{
    /// Create a new Simulacrum instance using the provided `rng`.
    ///
    /// This allows you to create a fully deterministic initial chainstate when a seeded rng is
    /// used.
    ///
    /// ```
    /// use simulacrum::Simulacrum;
    /// use rand::{SeedableRng, rngs::StdRng};
    ///
    /// # fn main() {
    /// let mut rng = StdRng::seed_from_u64(1);
    /// let simulacrum = Simulacrum::new_with_rng(rng);
    /// # }
    /// ```
    pub fn new_with_rng(mut rng: R) -> Self {
        let config = ConfigBuilder::new_with_temp_dir()
            .rng(&mut rng)
            .with_chain_start_timestamp_ms(1)
            .deterministic_committee_size(NonZeroUsize::new(1).unwrap())
            .build();
        Self::new_with_network_config_in_mem(&config, rng)
    }

    /// Create a new Simulacrum instance with a specific protocol version.
    pub fn new_with_protocol_version(mut rng: R, protocol_version: ProtocolVersion) -> Self {
        let config = ConfigBuilder::new_with_temp_dir()
            .rng(&mut rng)
            .with_chain_start_timestamp_ms(1)
            .deterministic_committee_size(NonZeroUsize::new(1).unwrap())
            .with_protocol_version(protocol_version)
            .build();
        Self::new_with_network_config_in_mem(&config, rng)
    }

    pub fn new_with_protocol_version_and_accounts(
        mut rng: R,
        chain_start_timestamp_ms: u64,
        protocol_version: ProtocolVersion,
        account_configs: Vec<AccountConfig>,
    ) -> Self {
        let config = ConfigBuilder::new_with_temp_dir()
            .rng(&mut rng)
            .with_chain_start_timestamp_ms(chain_start_timestamp_ms)
            .deterministic_committee_size(NonZeroUsize::new(1).unwrap())
            .with_protocol_version(protocol_version)
            .with_accounts(account_configs)
            .build();
        Self::new_with_network_config_in_mem(&config, rng)
    }

    fn new_with_network_config_in_mem(config: &NetworkConfig, rng: R) -> Self {
        let store = InMemoryStore::new(&config.genesis);
        Self::new_with_network_config_store(config, rng, store)
    }
}

impl<R, S: store::SimulatorStore> Simulacrum<R, S> {
    pub fn new_with_network_config_store(config: &NetworkConfig, rng: R, store: S) -> Self {
        let keystore = KeyStore::from_network_config(config);
        let checkpoint_builder = MockCheckpointBuilder::new(config.genesis.checkpoint());

        let genesis = &config.genesis;
        let chain_identifier = (*genesis.checkpoint().digest()).into();
        let epoch_state = EpochState::new(genesis.sui_system_object(), chain_identifier);

        Self {
            rng,
            keystore,
            genesis: genesis.clone(),
            store,
            checkpoint_builder,
            epoch_state,
            deny_config: TransactionDenyConfig::default(),
            verifier_signing_config: VerifierSigningConfig::default(),
            data_ingestion_path: None,
        }
    }

    /// Create a new Simulacrum instance with the provided custom state.
    ///
    /// Useful for testing specific scenarios or starting from a non-genesis state.
    ///
    /// Note: the `system_state` should represent the state of the system that exists after the
    /// provided `checkpoint`. The `chain_identifier` must match the identity exposed to clients
    /// because Simulacrum uses it to validate chain-bound transactions.
    pub fn new_from_custom_state(
        keystore: KeyStore,
        checkpoint: VerifiedCheckpoint,
        system_state: SuiSystemState,
        chain_identifier: ChainIdentifier,
        config: &NetworkConfig,
        store: S,
        rng: R,
    ) -> Self {
        let checkpoint_builder = MockCheckpointBuilder::new(checkpoint);
        let epoch_state = EpochState::new(system_state, chain_identifier);
        Self {
            rng,
            keystore,
            genesis: config.genesis.clone(),
            store,
            checkpoint_builder,
            epoch_state,
            deny_config: TransactionDenyConfig::default(),
            verifier_signing_config: VerifierSigningConfig::default(),
            data_ingestion_path: None,
        }
    }

    /// Simulate a transaction without committing its outputs.
    pub fn simulate_transaction(
        &self,
        transaction: TransactionData,
        checks: TransactionChecks,
        allow_mock_gas_coin: bool,
    ) -> SuiResult<SimulateTransactionResult>
    where
        S: Send + Sync,
    {
        self.epoch_state.simulate_transaction(
            &self.store,
            &self.deny_config,
            &self.verifier_signing_config,
            transaction,
            checks,
            allow_mock_gas_coin,
        )
    }

    /// Execute a transaction, allowing empty-signature sender impersonation.
    ///
    /// Transactions with signatures are verified normally. Transactions with an empty signature
    /// list are treated as an explicit impersonation request and skip user-signature verification,
    /// while preserving the normal execution-time input checks.
    ///
    /// # Arguments
    /// * `transaction` - The transaction to execute
    ///
    /// # Returns
    /// The transaction effects and optional execution error
    pub fn execute_transaction_impersonating(
        &mut self,
        transaction: Transaction,
    ) -> anyhow::Result<(TransactionEffects, Option<ExecutionError>)> {
        let verified_transaction = if transaction.data().tx_signatures().is_empty() {
            VerifiedTransaction::new_unchecked(transaction)
        } else {
            transaction
                .try_into_verified_for_testing(self.epoch_state.epoch(), &self.verify_params())?
        };

        self.execute_transaction_impl(verified_transaction)
    }

    /// Signature flags from the simulated protocol config, like a validator's.
    /// Execution here skips `validity_check`, so nothing else gates a scheme.
    fn verify_params(&self) -> VerifyParams {
        let config = self.epoch_state.protocol_config();
        VerifyParams {
            zklogin_circuit_mode: config.zklogin_circuit_mode(),
            verify_legacy_zklogin_address: config.verify_legacy_zklogin_address(),
            accept_zklogin_in_multisig: config.accept_zklogin_in_multisig(),
            accept_passkey_in_multisig: config.accept_passkey_in_multisig(),
            accept_mldsa65_in_multisig: config.mldsa65_auth(),
            accept_secp384r1: config.secp384r1_auth(),
            zklogin_max_epoch_upper_bound_delta: config.zklogin_max_epoch_upper_bound_delta(),
            additional_multisig_checks: config.additional_multisig_checks(),
            validate_zklogin_public_identifier: config.validate_zklogin_public_identifier(),
            secp256r1_strict_public_keys: config.secp256r1_strict_public_keys(),
            ..Default::default()
        }
    }

    /// Attempts to execute the provided Transaction.
    ///
    /// The provided Transaction undergoes the same types of checks that a Validator does prior to
    /// signing and executing in the production system. Some of these checks are as follows:
    /// - User signature is valid
    /// - Sender owns all OwnedObject inputs
    /// - etc
    ///
    /// If the above checks are successful then the transaction is immediately executed, enqueued
    /// to be included in the next checkpoint (the next time `create_checkpoint` is called) and the
    /// corresponding TransactionEffects are returned.
    pub fn execute_transaction(
        &mut self,
        transaction: Transaction,
    ) -> anyhow::Result<(TransactionEffects, Option<ExecutionError>)> {
        let transaction = transaction
            .try_into_verified_for_testing(self.epoch_state.epoch(), &self.verify_params())?;
        self.execute_transaction_impl(transaction)
    }

    fn execute_transaction_impl(
        &mut self,
        transaction: VerifiedTransaction,
    ) -> anyhow::Result<(TransactionEffects, Option<ExecutionError>)> {
        let (inner_temporary_store, _, effects, execution_error_opt) =
            self.epoch_state.execute_transaction(
                &self.store,
                &self.deny_config,
                &self.verifier_signing_config,
                &transaction,
            )?;

        let InnerTemporaryStore {
            written, events, ..
        } = inner_temporary_store;

        self.store.insert_executed_transaction(
            transaction.clone(),
            effects.clone(),
            events,
            written,
        );

        // Insert into checkpoint builder
        self.checkpoint_builder
            .push_transaction(transaction, effects.clone());
        Ok((effects, execution_error_opt.err()))
    }

    fn execute_system_transaction(
        &mut self,
        transaction: Transaction,
    ) -> anyhow::Result<(TransactionEffects, Option<ExecutionError>)> {
        let transaction = VerifiedTransaction::new_unchecked(transaction);
        self.execute_transaction_impl(transaction)
    }

    /// Creates the next Checkpoint using the Transactions enqueued since the last checkpoint was
    /// created.
    pub fn create_checkpoint(&mut self) -> VerifiedCheckpoint {
        if self.epoch_state.protocol_config().enable_accumulators() {
            let (settlement_txns, checkpoint_height) = self
                .checkpoint_builder
                .get_settlement_txns(self.epoch_state.protocol_config());

            // Execute settlement transactions and collect their effects
            let mut settlement_effects = Vec::with_capacity(settlement_txns.len());
            for txn in settlement_txns {
                let (effects, _) = self
                    .execute_system_transaction(txn)
                    .expect("settlement txn cannot fail");
                effects.status().unwrap();
                settlement_effects.push(effects);
            }

            // Build and execute the barrier transaction using settlement effects
            let barrier_tx = self
                .checkpoint_builder
                .get_barrier_tx(checkpoint_height, &settlement_effects);
            let barrier_effects = self
                .execute_system_transaction(barrier_tx)
                .expect("barrier txn cannot fail")
                .0;
            barrier_effects.status().unwrap();

            let committed_accumulator_versions = settlement_effects
                .iter()
                .chain(std::iter::once(&barrier_effects))
                .flat_map(TransactionEffectsAPI::object_changes)
                .filter(|change| change.id == SUI_ACCUMULATOR_ROOT_OBJECT_ID)
                .filter_map(|change| change.input_version)
                .collect();
            self.epoch_state
                .commit_accumulator_versions(committed_accumulator_versions);
        }

        let committee = CommitteeWithKeys::new(&self.keystore, self.epoch_state.committee());
        let (checkpoint, contents, _) = self
            .checkpoint_builder
            .build(&committee, self.store.get_clock().timestamp_ms());
        self.store.insert_checkpoint(checkpoint.clone());
        self.store.insert_checkpoint_contents(contents.clone());
        self.process_data_ingestion(checkpoint.clone(), contents)
            .unwrap();
        checkpoint
    }

    /// Advances the clock by `duration`.
    ///
    /// This creates and executes a ConsensusCommitPrologue transaction which advances the chain
    /// Clock by the provided duration.
    pub fn advance_clock(&mut self, duration: std::time::Duration) -> TransactionEffects {
        let epoch = self.epoch_state.epoch();
        let round = self.epoch_state.next_consensus_round();
        let timestamp_ms = self.store.get_clock().timestamp_ms() + duration.as_millis() as u64;

        let consensus_commit_prologue_transaction =
            VerifiedTransaction::new_consensus_commit_prologue_v3(
                epoch,
                round,
                timestamp_ms,
                ConsensusCommitDigest::default(),
                ConsensusDeterminedVersionAssignments::empty_for_testing(),
            );

        self.execute_transaction(consensus_commit_prologue_transaction.into())
            .expect("advancing the clock cannot fail")
            .0
    }

    /// Advances the epoch.
    ///
    /// This creates and executes an EndOfEpoch transaction which advances the chain into the next
    /// epoch. Since it is required to be the final transaction in an epoch, the final checkpoint in
    /// the epoch is also created.
    ///
    /// The `config` parameter controls which special end-of-epoch transactions are created
    /// as part of this epoch change.
    ///
    /// NOTE: This function does not currently support updating the protocol version
    pub fn advance_epoch(&mut self, config: AdvanceEpochConfig) {
        let next_epoch = self.epoch_state.epoch() + 1;
        let next_epoch_protocol_version = self.epoch_state.protocol_version();
        let gas_cost_summary = self.checkpoint_builder.epoch_rolling_gas_cost_summary();
        let epoch_start_timestamp_ms = self.store.get_clock().timestamp_ms();

        let next_epoch_system_package_bytes = if let Some(snapshot_version) =
            config.system_packages_snapshot
        {
            let packages = match load_bytecode_snapshot(snapshot_version) {
                Ok(snapshot_packages) => snapshot_packages,
                Err(e) => {
                    panic!("Failed to load bytecode snapshot for version {snapshot_version}: {e}");
                }
            };

            packages
                .into_iter()
                .map(|pkg| (SequenceNumber::from(1u64), pkg.bytes, pkg.dependencies))
                .collect()
        } else {
            vec![]
        };

        let mut kinds = vec![];

        if config.create_random_state {
            kinds.push(EndOfEpochTransactionKind::new_randomness_state_create());
        }

        if config.create_authenticator_state {
            kinds.push(EndOfEpochTransactionKind::new_authenticator_state_create());
        }

        if config.create_authenticator_state_expire {
            let current_epoch = self.epoch_state.epoch();
            kinds.push(EndOfEpochTransactionKind::new_authenticator_state_expire(
                current_epoch,
                SequenceNumber::from(1),
            ));
        }

        if config.create_deny_list_state {
            kinds.push(EndOfEpochTransactionKind::new_deny_list_state_create());
        }

        if config.create_bridge_state {
            // Use a default test chain identifier for bridge state creation
            let chain_id = ChainIdentifier::default();
            kinds.push(EndOfEpochTransactionKind::new_bridge_create(chain_id));
        }

        if config.create_bridge_committee {
            // Use a default sequence number for bridge committee initialization
            let bridge_version = SequenceNumber::from(1);
            kinds.push(EndOfEpochTransactionKind::init_bridge_committee(
                bridge_version,
            ));
        }

        kinds.push(EndOfEpochTransactionKind::new_change_epoch(
            next_epoch,
            next_epoch_protocol_version,
            gas_cost_summary.storage_cost,
            gas_cost_summary.computation_cost,
            gas_cost_summary.storage_rebate,
            gas_cost_summary.non_refundable_storage_fee,
            epoch_start_timestamp_ms,
            next_epoch_system_package_bytes,
        ));

        let tx = VerifiedTransaction::new_end_of_epoch_transaction(kinds);
        self.execute_transaction(tx.into())
            .expect("advancing the epoch cannot fail");

        let new_epoch_state = EpochState::new_with_protocol_config(
            self.store.get_system_state(),
            self.epoch_state.protocol_config().clone(),
            self.epoch_state.chain_identifier(),
        );
        let end_of_epoch_data = EndOfEpochData {
            next_epoch_committee: new_epoch_state.committee().voting_rights.clone(),
            next_epoch_protocol_version,
            epoch_commitments: vec![],
        };
        let committee = CommitteeWithKeys::new(&self.keystore, self.epoch_state.committee());
        let (checkpoint, contents, _) = self.checkpoint_builder.build_end_of_epoch(
            &committee,
            self.store.get_clock().timestamp_ms(),
            next_epoch,
            end_of_epoch_data,
        );

        self.store.insert_checkpoint(checkpoint.clone());
        self.store.insert_checkpoint_contents(contents.clone());
        self.process_data_ingestion(checkpoint, contents).unwrap();
        self.epoch_state = new_epoch_state;
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    pub fn keystore(&self) -> &KeyStore {
        &self.keystore
    }

    pub fn epoch_start_state(&self) -> &EpochStartSystemState {
        self.epoch_state.epoch_start_state()
    }

    pub fn system_state(&self) -> SuiSystemState {
        self.store.get_system_state()
    }

    pub fn protocol_config(&self) -> &ProtocolConfig {
        self.epoch_state.protocol_config()
    }

    /// Return a handle to the internally held RNG.
    ///
    /// Returns a handle to the RNG used to create this Simulacrum for use as a source of
    /// randomness. Using a seeded RNG to build a Simulacrum and then utilizing the stored RNG as a
    /// source of randomness can lead to a fully deterministic chain evolution.
    pub fn rng(&mut self) -> &mut R {
        &mut self.rng
    }

    /// Return the reference gas price for the current epoch
    pub fn reference_gas_price(&self) -> u64 {
        self.epoch_state.reference_gas_price()
    }

    /// Create a new account and credit it with `amount` gas units from a faucet account. Returns
    /// the account, its keypair, and a reference to the gas object it was funded with.
    ///
    /// ```
    /// use simulacrum::Simulacrum;
    /// use sui_types::base_types::SuiAddress;
    /// use sui_types::gas_coin::MIST_PER_SUI;
    ///
    /// # fn main() {
    /// let mut simulacrum = Simulacrum::new();
    /// let (account, kp, gas) = simulacrum.funded_account(MIST_PER_SUI).unwrap();
    ///
    /// // `account` is a fresh SuiAddress that owns a Coin<SUI> object with single SUI in it,
    /// // referred to by `gas`.
    /// // ...
    /// # }
    /// ```
    pub fn funded_account(
        &mut self,
        amount: u64,
    ) -> Result<(SuiAddress, AccountKeyPair, ObjectRef)> {
        let (address, key) = get_account_key_pair();
        let fx = self.request_gas(address, amount)?;
        ensure!(fx.status().is_ok(), "Failed to request gas for account");

        let gas = fx
            .created()
            .into_iter()
            .find_map(|(oref, owner)| {
                matches!(owner, Owner::AddressOwner(owner) if owner == address).then_some(oref)
            })
            .context("Could not find created object")?;

        Ok((address, key, gas))
    }

    /// Request that `amount` Mist be sent to `address` from a faucet account.
    ///
    /// ```
    /// use simulacrum::Simulacrum;
    /// use sui_types::base_types::SuiAddress;
    /// use sui_types::gas_coin::MIST_PER_SUI;
    ///
    /// # fn main() {
    /// let mut simulacrum = Simulacrum::new();
    /// let address = SuiAddress::generate(simulacrum.rng());
    /// simulacrum.request_gas(address, MIST_PER_SUI).unwrap();
    ///
    /// // `account` now has a Coin<SUI> object with single SUI in it.
    /// // ...
    /// # }
    /// ```
    pub fn request_gas(&mut self, address: SuiAddress, amount: u64) -> Result<TransactionEffects> {
        // For right now we'll just use the first account as the `faucet` account. We may want to
        // explicitly cordon off the faucet account from the rest of the accounts though.
        let (sender, key) = self.keystore().accounts().next().unwrap();
        let object = self
            .store()
            .owned_objects(*sender)
            .find(|object| {
                object.is_gas_coin() && object.get_coin_value_unsafe() > amount + MIST_PER_SUI
            })
            .ok_or_else(|| {
                anyhow!("unable to find a coin with enough to satisfy request for {amount} Mist")
            })?;

        let gas_data = sui_types::transaction::GasData {
            payment: vec![object.compute_object_reference()],
            owner: *sender,
            price: self.reference_gas_price(),
            budget: MIST_PER_SUI,
        };

        let pt = {
            let mut builder =
                sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder::new();
            builder.transfer_sui(address, Some(amount));
            builder.finish()
        };

        let kind = sui_types::transaction::TransactionKind::ProgrammableTransaction(pt);
        let tx_data =
            sui_types::transaction::TransactionData::new_with_gas_data(kind, *sender, gas_data);
        let tx = Transaction::from_data_and_signer(tx_data, vec![key]);

        self.execute_transaction(tx).map(|x| x.0)
    }

    pub fn set_data_ingestion_path(&mut self, data_ingestion_path: PathBuf) {
        self.data_ingestion_path = Some(data_ingestion_path);
        let checkpoint = self.store.get_checkpoint_by_sequence_number(0).unwrap();
        let contents = self
            .store
            .get_checkpoint_contents(&checkpoint.content_digest);
        self.process_data_ingestion(checkpoint, contents.unwrap())
            .unwrap();
    }

    pub fn override_next_checkpoint_number(&mut self, number: CheckpointSequenceNumber) {
        let committee = CommitteeWithKeys::new(&self.keystore, self.epoch_state.committee());
        self.checkpoint_builder
            .override_next_checkpoint_number(number, &committee);
    }

    fn process_data_ingestion(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> anyhow::Result<()> {
        if let Some(path) = &self.data_ingestion_path {
            let sequence_number = checkpoint.sequence_number;
            let checkpoint_data = self.get_checkpoint_data(checkpoint, checkpoint_contents)?;

            let mask = FieldMask::from_paths([
                rpc::v2::Checkpoint::path_builder().sequence_number(),
                rpc::v2::Checkpoint::path_builder().summary().bcs().value(),
                rpc::v2::Checkpoint::path_builder().signature().finish(),
                rpc::v2::Checkpoint::path_builder().contents().bcs().value(),
                rpc::v2::Checkpoint::path_builder()
                    .transactions()
                    .transaction()
                    .bcs()
                    .value(),
                rpc::v2::Checkpoint::path_builder()
                    .transactions()
                    .effects()
                    .bcs()
                    .value(),
                rpc::v2::Checkpoint::path_builder()
                    .transactions()
                    .effects()
                    .unchanged_loaded_runtime_objects()
                    .finish(),
                rpc::v2::Checkpoint::path_builder()
                    .transactions()
                    .events()
                    .bcs()
                    .value(),
                rpc::v2::Checkpoint::path_builder()
                    .objects()
                    .objects()
                    .bcs()
                    .value(),
            ]);

            let proto_checkpoint = rpc::v2::Checkpoint::merge_from(&checkpoint_data, &mask.into());
            let proto_bytes = proto_checkpoint.encode_to_vec();
            let compressed = zstd::encode_all(&proto_bytes[..], 3)?;

            let file_name = format!("{}.binpb.zst", sequence_number);
            std::fs::create_dir_all(path)?;
            std::fs::write(path.join(file_name), compressed)?;
        }
        Ok(())
    }
}

pub struct CommitteeWithKeys<'a> {
    keystore: &'a KeyStore,
    committee: &'a Committee,
}

impl<'a> CommitteeWithKeys<'a> {
    fn new(keystore: &'a KeyStore, committee: &'a Committee) -> Self {
        Self {
            keystore,
            committee,
        }
    }

    pub fn keystore(&self) -> &KeyStore {
        self.keystore
    }
}

impl ValidatorKeypairProvider for CommitteeWithKeys<'_> {
    fn get_validator_key(&self, name: &AuthorityName) -> &dyn Signer<AuthoritySignature> {
        self.keystore.validator(name).unwrap()
    }

    fn get_committee(&self) -> &Committee {
        self.committee
    }
}

impl<T, V: store::SimulatorStore> ObjectStore for Simulacrum<T, V> {
    fn get_object(&self, object_id: &ObjectID) -> Option<Object> {
        store::SimulatorStore::get_object(&self.store, object_id)
    }

    fn get_object_by_key(&self, object_id: &ObjectID, version: VersionNumber) -> Option<Object> {
        self.store.get_object_by_key(object_id, version)
    }
}

impl<T, V: store::SimulatorStore> BackingPackageStore for Simulacrum<T, V> {
    fn get_package_object(&self, package_id: &ObjectID) -> SuiResult<Option<PackageObject>> {
        self.store.get_package_object(package_id)
    }
}

impl<T, V: store::SimulatorStore> RuntimeObjectResolver for Simulacrum<T, V> {
    fn read_child_object(
        &self,
        parent: &ObjectID,
        child: &ObjectID,
        child_version_upper_bound: SequenceNumber,
    ) -> SuiResult<Option<Object>> {
        self.store
            .read_child_object(parent, child, child_version_upper_bound)
    }

    fn get_object_received_at_version(
        &self,
        owner: &ObjectID,
        receiving_object_id: &ObjectID,
        receive_object_at_version: SequenceNumber,
        epoch_id: EpochId,
    ) -> SuiResult<Option<Object>> {
        self.store.get_object_received_at_version(
            owner,
            receiving_object_id,
            receive_object_at_version,
            epoch_id,
        )
    }
}

impl<T, V: store::SimulatorStore> ReadStore for Simulacrum<T, V> {
    fn get_committee(
        &self,
        _epoch: sui_types::committee::EpochId,
    ) -> Option<std::sync::Arc<Committee>> {
        todo!()
    }

    fn get_latest_checkpoint(&self) -> sui_types::storage::error::Result<VerifiedCheckpoint> {
        Ok(self.store().get_highest_checkpint().unwrap())
    }

    fn get_latest_epoch_id(&self) -> sui_types::storage::error::Result<EpochId> {
        Ok(self.epoch_state.epoch())
    }

    fn get_highest_verified_checkpoint(
        &self,
    ) -> sui_types::storage::error::Result<VerifiedCheckpoint> {
        todo!()
    }

    fn get_highest_synced_checkpoint(
        &self,
    ) -> sui_types::storage::error::Result<VerifiedCheckpoint> {
        todo!()
    }

    fn get_lowest_available_checkpoint(
        &self,
    ) -> sui_types::storage::error::Result<sui_types::messages_checkpoint::CheckpointSequenceNumber>
    {
        // TODO wire this up to the underlying sim store, for now this will work since we never
        // prune the sim store
        Ok(0)
    }

    fn get_checkpoint_by_digest(
        &self,
        digest: &sui_types::messages_checkpoint::CheckpointDigest,
    ) -> Option<VerifiedCheckpoint> {
        self.store().get_checkpoint_by_digest(digest)
    }

    fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: sui_types::messages_checkpoint::CheckpointSequenceNumber,
    ) -> Option<VerifiedCheckpoint> {
        self.store()
            .get_checkpoint_by_sequence_number(sequence_number)
    }

    fn get_checkpoint_contents_by_digest(
        &self,
        digest: &sui_types::messages_checkpoint::CheckpointContentsDigest,
    ) -> Option<sui_types::messages_checkpoint::CheckpointContents> {
        self.store().get_checkpoint_contents(digest)
    }

    fn get_checkpoint_contents_by_sequence_number(
        &self,
        _sequence_number: sui_types::messages_checkpoint::CheckpointSequenceNumber,
    ) -> Option<sui_types::messages_checkpoint::CheckpointContents> {
        todo!()
    }

    fn get_transaction(
        &self,
        tx_digest: &sui_types::digests::TransactionDigest,
    ) -> Option<Arc<VerifiedTransaction>> {
        self.store().get_transaction(tx_digest).map(Arc::new)
    }

    fn get_transaction_effects(
        &self,
        tx_digest: &sui_types::digests::TransactionDigest,
    ) -> Option<TransactionEffects> {
        self.store().get_transaction_effects(tx_digest)
    }

    fn get_events(
        &self,
        event_digest: &sui_types::digests::TransactionDigest,
    ) -> Option<sui_types::effects::TransactionEvents> {
        self.store().get_transaction_events(event_digest)
    }

    fn get_full_checkpoint_contents(
        &self,
        _sequence_number: Option<sui_types::messages_checkpoint::CheckpointSequenceNumber>,
        _digest: &sui_types::messages_checkpoint::CheckpointContentsDigest,
    ) -> Option<sui_types::messages_checkpoint::VersionedFullCheckpointContents> {
        todo!()
    }

    fn get_unchanged_loaded_runtime_objects(
        &self,
        _digest: &sui_types::digests::TransactionDigest,
    ) -> Option<Vec<ObjectKey>> {
        None
    }

    fn get_transaction_checkpoint(
        &self,
        _digest: &sui_types::digests::TransactionDigest,
    ) -> Option<CheckpointSequenceNumber> {
        None
    }
}

impl<T: Send + Sync, V: store::SimulatorStore + Send + Sync> RpcStateReader for Simulacrum<T, V> {
    fn get_lowest_available_checkpoint_objects(
        &self,
    ) -> sui_types::storage::error::Result<CheckpointSequenceNumber> {
        Ok(0)
    }

    fn get_chain_identifier(
        &self,
    ) -> sui_types::storage::error::Result<sui_types::digests::ChainIdentifier> {
        Ok(self
            .store()
            .get_checkpoint_by_sequence_number(0)
            .unwrap()
            .digest()
            .to_owned()
            .into())
    }

    fn indexes(&self) -> Option<&dyn sui_types::storage::RpcIndexes> {
        None
    }
}

impl Simulacrum {
    /// Generate a random transfer transaction.
    /// TODO: This is here today to make it easier to write tests. But we should utilize all the
    /// existing code for generating transactions in sui-test-transaction-builder by defining a trait
    /// that both WalletContext and Simulacrum implement. Then we can remove this function.
    pub fn transfer_txn(&mut self, recipient: SuiAddress) -> (Transaction, u64) {
        let (sender, key) = self.keystore().accounts().next().unwrap();
        let sender = *sender;

        let object = self
            .store()
            .owned_objects(sender)
            .find(|object| object.is_gas_coin())
            .unwrap();
        let gas_coin = GasCoin::try_from(object).unwrap();
        let transfer_amount = gas_coin.value() / 2;

        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            builder.transfer_sui(recipient, Some(transfer_amount));
            builder.finish()
        };

        let kind = TransactionKind::ProgrammableTransaction(pt);
        let gas_data = GasData {
            payment: vec![object.compute_object_reference()],
            owner: sender,
            price: self.reference_gas_price(),
            budget: 1_000_000_000,
        };
        let tx_data = TransactionData::new_with_gas_data(kind, sender, gas_data);
        let tx = Transaction::from_data_and_signer(tx_data, vec![key]);
        (tx, transfer_amount)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rand::{SeedableRng, rngs::StdRng};
    use sui_types::{
        base_types::SuiAddress,
        crypto::{SignatureScheme, SuiKeyPair},
        effects::TransactionEffectsAPI,
        gas_coin::GasCoin,
        transaction::TransactionDataAPI,
    };

    use super::*;

    #[test]
    fn deterministic_genesis() {
        let rng = StdRng::from_seed([9; 32]);
        let chain1 = Simulacrum::new_with_rng(rng);
        let genesis_checkpoint_digest1 = *chain1
            .store()
            .get_checkpoint_by_sequence_number(0)
            .unwrap()
            .digest();

        let rng = StdRng::from_seed([9; 32]);
        let chain2 = Simulacrum::new_with_rng(rng);
        let genesis_checkpoint_digest2 = *chain2
            .store()
            .get_checkpoint_by_sequence_number(0)
            .unwrap()
            .digest();

        assert_eq!(genesis_checkpoint_digest1, genesis_checkpoint_digest2);

        // Ensure the committees are different when using different seeds
        let rng = StdRng::from_seed([0; 32]);
        let chain3 = Simulacrum::new_with_rng(rng);

        assert_ne!(
            chain1.store().get_committee_by_epoch(0),
            chain3.store().get_committee_by_epoch(0),
        );
    }

    #[test]
    fn simple() {
        let steps = 10;
        let mut chain = Simulacrum::new();

        let clock = chain.store().get_clock();
        let start_time_ms = clock.timestamp_ms();
        println!("clock: {:#?}", clock);
        for _ in 0..steps {
            chain.advance_clock(Duration::from_millis(1));
            chain.create_checkpoint();
            let clock = chain.store().get_clock();
            println!("clock: {:#?}", clock);
        }
        let end_time_ms = chain.store().get_clock().timestamp_ms();
        assert_eq!(end_time_ms - start_time_ms, steps);
        dbg!(chain.store().get_highest_checkpint());
    }

    #[test]
    fn simple_epoch() {
        let steps = 10;
        let mut chain = Simulacrum::new();

        let start_epoch = chain.store.get_highest_checkpint().unwrap().epoch;
        for i in 0..steps {
            chain.advance_epoch(AdvanceEpochConfig::default());
            chain.advance_clock(Duration::from_millis(1));
            chain.create_checkpoint();
            println!("{i}");
        }
        let end_epoch = chain.store.get_highest_checkpint().unwrap().epoch;
        assert_eq!(end_epoch - start_epoch, steps);
        dbg!(chain.store().get_highest_checkpint());
    }

    #[test]
    fn simulate_transaction_does_not_commit_outputs() {
        let mut sim = Simulacrum::new();
        let recipient = SuiAddress::random_for_testing_only();
        let (tx, _) = sim.transfer_txn(recipient);
        let transaction = tx.data().transaction_data().clone();
        let transaction_digest = transaction.digest();
        let gas_id = transaction.gas_data().payment[0].0;
        let gas_before = SimulatorStore::get_object(sim.store(), &gas_id).unwrap();
        let checkpoint_before = sim.store().get_highest_checkpint().unwrap();

        let result = sim
            .simulate_transaction(transaction, TransactionChecks::Enabled, false)
            .unwrap();

        assert!(result.effects.status().is_ok());
        assert_eq!(result.suggested_gas_price, Some(sim.reference_gas_price()));
        assert!(sim.store().get_transaction(&transaction_digest).is_none());
        assert!(
            sim.store()
                .get_transaction_effects(&transaction_digest)
                .is_none()
        );
        assert!(
            sim.store()
                .get_transaction_events(&transaction_digest)
                .is_none()
        );
        assert_eq!(
            SimulatorStore::get_object(sim.store(), &gas_id),
            Some(gas_before)
        );
        assert!(sim.store().owned_objects(recipient).next().is_none());
        assert_eq!(
            sim.store().get_highest_checkpint().unwrap().digest(),
            checkpoint_before.digest()
        );

        let executed_effects = sim.execute_transaction(tx).unwrap().0;
        assert_eq!(result.effects, executed_effects);
    }

    #[test]
    fn simulate_transaction_uses_custom_chain_identifier() {
        use sui_types::digests::get_testnet_chain_identifier;
        use sui_types::transaction::TransactionExpiration;

        let mut rng = OsRng;
        let config = ConfigBuilder::new_with_temp_dir()
            .rng(&mut rng)
            .with_chain_start_timestamp_ms(1)
            .deterministic_committee_size(NonZeroUsize::MIN)
            .build();
        let chain_identifier = get_testnet_chain_identifier();
        assert_ne!(
            chain_identifier,
            ChainIdentifier::from(*config.genesis.checkpoint().digest()),
        );

        let store = InMemoryStore::new(&config.genesis);
        let keystore = KeyStore::from_network_config(&config);
        let mut sim = Simulacrum::new_from_custom_state(
            keystore,
            config.genesis.checkpoint(),
            config.genesis.sui_system_object(),
            chain_identifier,
            &config,
            store,
            rng,
        );

        let (tx, _) = sim.transfer_txn(SuiAddress::random_for_testing_only());
        let mut transaction = tx.data().transaction_data().clone();
        *transaction.expiration_mut_for_testing() = TransactionExpiration::ValidDuring {
            min_epoch: Some(0),
            max_epoch: Some(0),
            min_timestamp: None,
            max_timestamp: None,
            chain: chain_identifier,
            nonce: 0,
        };

        let result = sim
            .simulate_transaction(transaction, TransactionChecks::Enabled, false)
            .expect("simulation should use the configured chain identifier");
        assert!(result.effects.status().is_ok());
    }

    #[test]
    fn transfer() {
        let mut sim = Simulacrum::new();
        let recipient = SuiAddress::random_for_testing_only();
        let (tx, transfer_amount) = sim.transfer_txn(recipient);

        let gas_id = tx.data().transaction_data().gas_data().payment[0].0;
        let effects = sim.execute_transaction(tx).unwrap().0;
        let gas_summary = effects.gas_cost_summary();
        let gas_paid = gas_summary.net_gas_usage();

        assert_eq!(
            (transfer_amount as i64 - gas_paid) as u64,
            store::SimulatorStore::get_object(sim.store(), &gas_id)
                .and_then(|object| GasCoin::try_from(&object).ok())
                .unwrap()
                .value()
        );

        assert_eq!(
            transfer_amount,
            sim.store()
                .owned_objects(recipient)
                .next()
                .and_then(|object| GasCoin::try_from(object).ok())
                .unwrap()
                .value()
        );

        let checkpoint = sim.create_checkpoint();

        assert_eq!(&checkpoint.epoch_rolling_gas_cost_summary, gas_summary);
        if sim.epoch_state.protocol_config().enable_accumulators() {
            assert_eq!(checkpoint.network_total_transactions, 3); // genesis + 1 user txn + 1 settlement txn
        } else {
            assert_eq!(checkpoint.network_total_transactions, 2); // genesis + 1 user txn
        };
    }

    // The scheme tests below install the process-wide protocol config override, so they must not
    // run at the same time under `cargo test`, which runs tests on parallel threads.
    static CONFIG_OVERRIDE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    // Execution skips `validity_check`, so the verify params are the only ML-DSA-65 gate here.
    #[test]
    fn mldsa65_follows_the_protocol_config() {
        let _lock = CONFIG_OVERRIDE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut key = vec![SignatureScheme::MLDSA65.flag()];
        key.extend([7; 32]);
        let kp = SuiKeyPair::from_bytes(&key).unwrap();
        let sender = SuiAddress::from(&kp.public());

        for enabled in [true, false] {
            let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
                config.set_mldsa65_auth_for_testing(enabled);
                config
            });
            let mut sim = Simulacrum::new();
            assert_eq!(sim.protocol_config().mldsa65_auth(), enabled);

            let (fund, _) = sim.transfer_txn(sender);
            sim.execute_transaction(fund).unwrap();
            let gas = sim.store().owned_objects(sender).next().unwrap();

            let pt = {
                let mut builder = ProgrammableTransactionBuilder::new();
                builder.transfer_sui(SuiAddress::ZERO, Some(1));
                builder.finish()
            };
            let gas_data = GasData {
                payment: vec![gas.compute_object_reference()],
                owner: sender,
                price: sim.reference_gas_price(),
                budget: 1_000_000_000,
            };
            let tx_data = TransactionData::new_with_gas_data(
                TransactionKind::ProgrammableTransaction(pt),
                sender,
                gas_data,
            );
            let res =
                sim.execute_transaction(Transaction::from_data_and_signer(tx_data, vec![&kp]));
            if enabled {
                assert!(res.unwrap().0.status().is_ok());
            } else {
                let err = res.unwrap_err();
                assert!(
                    err.to_string()
                        .contains("ML-DSA-65 signatures not supported"),
                    "{err}"
                );
            }
        }
    }

    // Execution skips `validity_check`, so the verify params are the only secp384r1 gate here.
    #[test]
    fn secp384r1_follows_the_protocol_config() {
        let _lock = CONFIG_OVERRIDE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut key = vec![SignatureScheme::Secp384r1.flag()];
        key.extend([7; 48]);
        let kp = SuiKeyPair::from_bytes(&key).unwrap();
        let sender = SuiAddress::from(&kp.public());

        for enabled in [true, false] {
            let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
                config.set_secp384r1_auth_for_testing(enabled);
                config
            });
            let mut sim = Simulacrum::new();
            assert_eq!(sim.protocol_config().secp384r1_auth(), enabled);

            let (fund, _) = sim.transfer_txn(sender);
            sim.execute_transaction(fund).unwrap();
            let gas = sim.store().owned_objects(sender).next().unwrap();

            let pt = {
                let mut builder = ProgrammableTransactionBuilder::new();
                builder.transfer_sui(SuiAddress::ZERO, Some(1));
                builder.finish()
            };
            let gas_data = GasData {
                payment: vec![gas.compute_object_reference()],
                owner: sender,
                price: sim.reference_gas_price(),
                budget: 1_000_000_000,
            };
            let tx_data = TransactionData::new_with_gas_data(
                TransactionKind::ProgrammableTransaction(pt),
                sender,
                gas_data,
            );
            let res =
                sim.execute_transaction(Transaction::from_data_and_signer(tx_data, vec![&kp]));
            if enabled {
                assert!(res.unwrap().0.status().is_ok());
            } else {
                let err = res.unwrap_err();
                assert!(
                    err.to_string()
                        .contains("secp384r1 signatures not supported"),
                    "{err}"
                );
            }
        }
    }
}
