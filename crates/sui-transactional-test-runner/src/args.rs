// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;

use crate::test_adapter::{FakeID, SuiTestAdapter};
use anyhow::{bail, ensure};
use clap;
use clap::{ArgAction, Args, Parser};
use move_compiler::editions::Flavor;
use move_core_types::parsing::{
    address::ParsedAddress,
    parser::Parser as MoveCLParser,
    parser::{parse_u64, parse_u256},
    types::ParsedType,
    values::ValueToken,
    values::{ParsableValue, ParsedValue},
};
use move_core_types::runtime_value::{MoveStruct, MoveValue};
use move_core_types::u256::U256;
use move_symbol_pool::Symbol;
use move_transactional_test_runner::tasks::{RunCommand, SyntaxChoice};
use sui_protocol_config::{Chain, ProtocolVersion};
use sui_types::accumulator_root::AccumulatorValue;
use sui_types::balance::Balance;
use sui_types::base_types::{SequenceNumber, SuiAddress};
use sui_types::coin_reservation::ParsedObjectRefWithdrawal;
use sui_types::move_package::UpgradePolicy;
use sui_types::object::{Object, Owner};
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::storage::ReadStore;
use sui_types::transaction::{
    Argument, CallArg, FundsWithdrawalArg, ObjectArg, SharedObjectMutability,
};

pub const SUI_ARGS_LONG: &str = "sui-args";
const DEFAULT_CONSISTENT_RANGE: usize = 300;

#[derive(Clone, Debug, clap::Parser)]
pub struct SuiRunArgs {
    #[clap(long = "sender")]
    pub sender: Option<String>,
    #[clap(long = "gas-price")]
    pub gas_price: Option<u64>,
    #[clap(long = "summarize")]
    pub summarize: bool,
}

#[derive(Debug, clap::Parser, Default)]
pub struct SuiPublishArgs {
    #[clap(long = "sender")]
    pub sender: Option<String>,
    #[clap(long = "upgradeable", action = clap::ArgAction::SetTrue)]
    pub upgradeable: bool,
    #[clap(long = "dependencies", num_args(1..))]
    pub dependencies: Vec<String>,
    #[clap(long = "gas-price")]
    pub gas_price: Option<u64>,
    #[clap(long = "dry-run")]
    pub dry_run: bool,
}

#[derive(Debug, clap::Parser)]
pub struct SuiInitArgs {
    #[clap(long = "accounts", num_args(1..))]
    pub accounts: Option<Vec<String>>,
    #[clap(long = "protocol-version")]
    pub protocol_version: Option<u64>,
    /// Chain to build the protocol config for (mainnet, testnet, unknown).
    /// Affects chain-gated feature flags. Defaults to `unknown`.
    #[clap(long = "chain", value_enum)]
    pub chain: Option<Chain>,
    #[clap(long = "max-gas")]
    pub max_gas: Option<u64>,
    #[clap(long = "simulator")]
    pub simulator: bool,
    #[clap(long = "num-custom-validator-accounts")]
    pub num_custom_validator_accounts: Option<u64>,
    #[clap(long = "reference-gas-price")]
    pub reference_gas_price: Option<u64>,
    #[clap(long = "default-gas-price")]
    pub default_gas_price: Option<u64>,
    #[clap(long = "flavor")]
    pub flavor: Option<Flavor>,
    #[clap(long = "consistent-range", default_value_t = DEFAULT_CONSISTENT_RANGE)]
    pub consistent_range: usize,
    /// Dir for simulacrum to write checkpoint files to. To be passed to the offchain indexer and
    /// reader.
    #[clap(long)]
    pub data_ingestion_path: Option<PathBuf>,
    /// URL for the Sui REST API. To be passed to the offchain indexer and reader.
    #[clap(long)]
    pub rest_api_url: Option<String>,
    /// Override the file format version used when serializing compiled modules
    #[clap(long = "file-format")]
    pub file_format_version: Option<u32>,
    /// Enable gasless feature for testing
    #[clap(long = "enable-gasless")]
    pub enable_gasless: bool,
    /// Set maximum size in bytes for Pure inputs in gasless transactions
    #[clap(long = "gasless-max-pure-input-bytes")]
    pub gasless_max_pure_input_bytes: Option<u64>,
    /// Set maximum number of unused Pure inputs in gasless transactions
    #[clap(long = "gasless-max-unused-inputs")]
    pub gasless_max_unused_inputs: Option<u64>,
    /// Enable a boolean protocol feature flag by name, e.g.
    /// `--enable-feature-flags zklogin_auth --enable-feature-flags enable_party_transfer`.
    /// Flag names match the field names of `FeatureFlags` in the sui-protocol-config crate.
    #[clap(long = "enable-feature-flags", action = ArgAction::Append)]
    pub enable_feature_flags: Vec<String>,
    /// Disable a boolean protocol feature flag by name.
    #[clap(long = "disable-feature-flags", action = ArgAction::Append)]
    pub disable_feature_flags: Vec<String>,
}

#[derive(Debug, clap::Parser)]
pub struct ViewObjectCommand {
    #[clap(value_parser = parse_fake_id)]
    pub id: FakeID,
    #[clap(long = "hide-contents")]
    pub hide_contents: bool,
}

#[derive(Debug, clap::Parser)]
pub struct ViewFundsCommand {
    #[clap(value_parser = ParsedType::parse)]
    pub funds_type: ParsedType,
    pub address: String,
}

#[derive(Debug, clap::Parser)]
pub struct TransferObjectCommand {
    #[clap(value_parser = parse_fake_id)]
    pub id: FakeID,
    #[clap(long = "recipient")]
    pub recipient: String,
    #[clap(long = "sender")]
    pub sender: Option<String>,
    #[clap(long = "gas-budget")]
    pub gas_budget: Option<u64>,
    #[clap(long = "address-balance-gas")]
    pub address_balance_gas: bool,
    #[clap(long = "gas-price")]
    pub gas_price: Option<u64>,
}

#[derive(Debug, clap::Parser)]
pub struct ConsensusCommitPrologueCommand {
    #[clap(long = "timestamp-ms")]
    pub timestamp_ms: u64,
}

#[derive(Debug, clap::Parser)]
pub struct ProgrammableTransactionCommand {
    #[clap(long = "sender")]
    pub sender: Option<String>,
    #[clap(long = "sponsor")]
    pub sponsor: Option<String>,
    #[clap(long = "gas-budget")]
    pub gas_budget: Option<u64>,
    #[clap(long = "address-balance-gas")]
    pub address_balance_gas: bool,
    #[clap(long = "gas-price")]
    pub gas_price: Option<u64>,
    #[clap(long = "gas-payment", value_parser = ParsedValue::<SuiExtraValueArgs>::parse)]
    pub gas_payment: Option<Vec<ParsedValue<SuiExtraValueArgs>>>,
    #[clap(long = "dev-inspect")]
    pub dev_inspect: bool,
    #[clap(long = "dry-run")]
    pub dry_run: bool,
    #[clap(long = "expiration")]
    pub expiration: Option<u64>,
    #[clap(
        long = "inputs",
        value_parser = ParsedValue::<SuiExtraValueArgs>::parse,
        num_args(1..),
        action = clap::ArgAction::Append,
    )]
    pub inputs: Vec<ParsedValue<SuiExtraValueArgs>>,
}

#[derive(Debug, clap::Parser)]
pub struct UpgradePackageCommand {
    #[clap(long = "package")]
    pub package: String,
    #[clap(long = "upgrade-capability", value_parser = parse_fake_id)]
    pub upgrade_capability: FakeID,
    #[clap(long = "dependencies", num_args(1..))]
    pub dependencies: Vec<String>,
    #[clap(long = "sender")]
    pub sender: String,
    #[clap(long = "gas-budget")]
    pub gas_budget: Option<u64>,
    #[clap(long = "address-balance-gas")]
    pub address_balance_gas: bool,
    #[clap(long = "dry-run")]
    pub dry_run: bool,
    #[clap(long = "syntax")]
    pub syntax: Option<SyntaxChoice>,
    #[clap(long = "policy", default_value="compatible", value_parser = parse_policy)]
    pub policy: u8,
    #[clap(long = "gas-price")]
    pub gas_price: Option<u64>,
}

#[derive(Debug, clap::Parser)]
pub struct StagePackageCommand {
    #[clap(long = "syntax")]
    pub syntax: Option<SyntaxChoice>,
    #[clap(long = "dependencies", num_args(1..))]
    pub dependencies: Vec<String>,
}

#[derive(Debug, clap::Parser)]
pub struct SetAddressCommand {
    pub address: String,
    #[clap(value_parser = ParsedValue::<SuiExtraValueArgs>::parse)]
    pub input: ParsedValue<SuiExtraValueArgs>,
}

#[derive(Debug, clap::Parser)]
pub struct AdvanceClockCommand {
    #[clap(long = "duration")]
    pub duration: Option<String>,
    #[clap(long = "duration-ns")]
    pub duration_ns: Option<u64>,
}

#[derive(Debug, clap::Parser)]
pub struct RunGraphqlCommand {
    #[clap(long = "show-usage")]
    pub show_usage: bool,
    #[clap(long = "show-headers")]
    pub show_headers: bool,
    #[clap(long = "show-service-version")]
    pub show_service_version: bool,
    #[clap(long, num_args(1..))]
    pub cursors: Vec<String>,
    #[clap(long)]
    pub wait_for_checkpoint_pruned: Option<u64>,
}

#[derive(Debug, clap::Parser)]
pub struct CreateCheckpointCommand {
    pub count: Option<u64>,
}

#[derive(Debug, clap::Parser)]
pub struct AdvanceEpochCommand {
    pub count: Option<u64>,
    #[clap(long = "protocol-version")]
    pub protocol_version: Option<u64>,
    #[clap(long = "create-random-state")]
    pub create_random_state: bool,
    #[clap(long = "create-authenticator-state")]
    pub create_authenticator_state: bool,
    #[clap(long = "create-authenticator-state-expire")]
    pub create_authenticator_state_expire: bool,
    #[clap(long = "create-deny-list-state")]
    pub create_deny_list_state: bool,
    #[clap(long = "create-bridge-state")]
    pub create_bridge_state: bool,
    #[clap(long = "create-bridge-committee")]
    pub create_bridge_committee: bool,
    #[clap(long = "system-packages-snapshot")]
    pub system_packages_snapshot: Option<u64>,
}

impl From<&AdvanceEpochCommand> for simulacrum::AdvanceEpochConfig {
    fn from(cmd: &AdvanceEpochCommand) -> Self {
        Self {
            protocol_version: cmd.protocol_version.map(ProtocolVersion::from),
            create_random_state: cmd.create_random_state,
            create_authenticator_state: cmd.create_authenticator_state,
            create_authenticator_state_expire: cmd.create_authenticator_state_expire,
            create_deny_list_state: cmd.create_deny_list_state,
            create_bridge_state: cmd.create_bridge_state,
            create_bridge_committee: cmd.create_bridge_committee,
            system_packages_snapshot: cmd.system_packages_snapshot,
        }
    }
}

#[derive(Debug, clap::Parser)]
pub struct SetRandomStateCommand {
    #[clap(long = "randomness-round")]
    pub randomness_round: u64,
    #[clap(long = "random-bytes")]
    pub random_bytes: String,
    #[clap(long = "randomness-initial-version")]
    pub randomness_initial_version: u64,
}

#[derive(Debug, clap::Parser)]
pub struct AuthenticatorStateUpdateCommand {
    #[clap(long = "round")]
    pub round: u64,
    /// List of JWK issuers (e.g., "google.com,microsoft.com").
    /// Key IDs will be automatically generated as "key1", "key2", etc.
    #[clap(long = "jwk-iss", action = clap::ArgAction::Append)]
    pub jwk_iss: Vec<String>,
    #[clap(long = "authenticator-obj-initial-shared-version")]
    pub authenticator_obj_initial_shared_version: Option<u64>,
}

#[derive(Debug, clap::Parser)]
pub struct GaslessAllowTokenCommand {
    #[clap(value_parser = ParsedType::parse)]
    pub token_type: ParsedType,
    #[clap(long = "min-transfer", default_value = "0")]
    pub min_transfer: u64,
}

#[derive(Debug)]
pub enum SuiSubcommand<ExtraValueArgs: ParsableValue, ExtraRunArgs: Parser> {
    ViewObject(ViewObjectCommand),
    ViewFunds(ViewFundsCommand),
    TransferObject(TransferObjectCommand),
    ConsensusCommitPrologue(ConsensusCommitPrologueCommand),
    ProgrammableTransaction(ProgrammableTransactionCommand),
    UpgradePackage(UpgradePackageCommand),
    StagePackage(StagePackageCommand),
    SetAddress(SetAddressCommand),
    CreateCheckpoint(CreateCheckpointCommand),
    AdvanceEpoch(AdvanceEpochCommand),
    AdvanceClock(AdvanceClockCommand),
    SetRandomState(SetRandomStateCommand),
    AuthenticatorStateUpdate(AuthenticatorStateUpdateCommand),
    GaslessAllowToken(GaslessAllowTokenCommand),
    ViewCheckpoint,
    RunGraphql(RunGraphqlCommand),
    Bench(RunCommand<ExtraValueArgs>, ExtraRunArgs),
    BenchProgrammable(ProgrammableTransactionCommand),
}

impl<ExtraValueArgs: ParsableValue, ExtraRunArgs: Parser> clap::FromArgMatches
    for SuiSubcommand<ExtraValueArgs, ExtraRunArgs>
{
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        Ok(match matches.subcommand() {
            Some(("view-object", matches)) => {
                SuiSubcommand::ViewObject(ViewObjectCommand::from_arg_matches(matches)?)
            }
            Some(("view-funds", matches)) => {
                SuiSubcommand::ViewFunds(ViewFundsCommand::from_arg_matches(matches)?)
            }
            Some(("transfer-object", matches)) => {
                SuiSubcommand::TransferObject(TransferObjectCommand::from_arg_matches(matches)?)
            }
            Some(("consensus-commit-prologue", matches)) => SuiSubcommand::ConsensusCommitPrologue(
                ConsensusCommitPrologueCommand::from_arg_matches(matches)?,
            ),
            Some(("programmable", matches)) => SuiSubcommand::ProgrammableTransaction(
                ProgrammableTransactionCommand::from_arg_matches(matches)?,
            ),
            Some(("upgrade", matches)) => {
                SuiSubcommand::UpgradePackage(UpgradePackageCommand::from_arg_matches(matches)?)
            }
            Some(("stage-package", matches)) => {
                SuiSubcommand::StagePackage(StagePackageCommand::from_arg_matches(matches)?)
            }
            Some(("set-address", matches)) => {
                SuiSubcommand::SetAddress(SetAddressCommand::from_arg_matches(matches)?)
            }
            Some(("create-checkpoint", matches)) => {
                SuiSubcommand::CreateCheckpoint(CreateCheckpointCommand::from_arg_matches(matches)?)
            }
            Some(("advance-epoch", matches)) => {
                SuiSubcommand::AdvanceEpoch(AdvanceEpochCommand::from_arg_matches(matches)?)
            }
            Some(("advance-clock", matches)) => {
                SuiSubcommand::AdvanceClock(AdvanceClockCommand::from_arg_matches(matches)?)
            }
            Some(("set-random-state", matches)) => {
                SuiSubcommand::SetRandomState(SetRandomStateCommand::from_arg_matches(matches)?)
            }
            Some(("authenticator-state-update", matches)) => {
                SuiSubcommand::AuthenticatorStateUpdate(
                    AuthenticatorStateUpdateCommand::from_arg_matches(matches)?,
                )
            }
            Some(("gasless-allow-token", matches)) => SuiSubcommand::GaslessAllowToken(
                GaslessAllowTokenCommand::from_arg_matches(matches)?,
            ),
            Some(("view-checkpoint", _)) => SuiSubcommand::ViewCheckpoint,
            Some(("run-graphql", matches)) => {
                SuiSubcommand::RunGraphql(RunGraphqlCommand::from_arg_matches(matches)?)
            }
            Some(("bench", matches)) => match matches.subcommand() {
                Some(("ptb", sub_matches)) => SuiSubcommand::BenchProgrammable(
                    ProgrammableTransactionCommand::from_arg_matches(sub_matches)?,
                ),
                _ => SuiSubcommand::Bench(
                    RunCommand::from_arg_matches(matches)?,
                    ExtraRunArgs::from_arg_matches(matches)?,
                ),
            },
            _ => {
                return Err(clap::Error::raw(
                    clap::error::ErrorKind::InvalidSubcommand,
                    "Invalid submcommand",
                ));
            }
        })
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

impl<ExtraValueArgs: ParsableValue, ExtraRunArgs: Parser> clap::CommandFactory
    for SuiSubcommand<ExtraValueArgs, ExtraRunArgs>
{
    fn command() -> clap::Command {
        clap::Command::new("sui_sub_command")
            .subcommand(ViewObjectCommand::command().name("view-object"))
            .subcommand(ViewFundsCommand::command().name("view-funds"))
            .subcommand(TransferObjectCommand::command().name("transfer-object"))
            .subcommand(ConsensusCommitPrologueCommand::command().name("consensus-commit-prologue"))
            .subcommand(ProgrammableTransactionCommand::command().name("programmable"))
            .subcommand(UpgradePackageCommand::command().name("upgrade"))
            .subcommand(StagePackageCommand::command().name("stage-package"))
            .subcommand(SetAddressCommand::command().name("set-address"))
            .subcommand(CreateCheckpointCommand::command().name("create-checkpoint"))
            .subcommand(AdvanceEpochCommand::command().name("advance-epoch"))
            .subcommand(AdvanceClockCommand::command().name("advance-clock"))
            .subcommand(SetRandomStateCommand::command().name("set-random-state"))
            .subcommand(
                AuthenticatorStateUpdateCommand::command().name("authenticator-state-update"),
            )
            .subcommand(GaslessAllowTokenCommand::command().name("gasless-allow-token"))
            .subcommand(clap::Command::new("view-checkpoint"))
            .subcommand(RunGraphqlCommand::command().name("run-graphql"))
            .subcommand(
                RunCommand::<ExtraValueArgs>::augment_args(ExtraRunArgs::command())
                    .name("bench")
                    .args_conflicts_with_subcommands(true)
                    .subcommand(ProgrammableTransactionCommand::command().name("ptb")),
            )
    }

    fn command_for_update() -> clap::Command {
        todo!()
    }
}

impl<ExtraValueArgs: ParsableValue, ExtraRunArgs: Parser> clap::Parser
    for SuiSubcommand<ExtraValueArgs, ExtraRunArgs>
{
}

#[derive(Clone, Debug)]
pub enum SuiExtraValueArgs {
    Object(FakeID, Option<SequenceNumber>),
    Digest(String),
    Receiving(FakeID, Option<SequenceNumber>),
    Owned(FakeID, Option<SequenceNumber>),
    Shared(SharedObjectMutability, FakeID, Option<SequenceNumber>),
    Withdraw(u64, ParsedType),
    CoinReservation(u64, ParsedType),
    AllowanceWithdraw(u64, ParsedType, ParsedAddress, FakeID),
    Seize(u64, ParsedType, ParsedAddress, FakeID),
}

#[derive(Clone)]
pub enum SuiValue {
    MoveValue(MoveValue),
    Object(FakeID, Option<SequenceNumber>),
    ObjVec(Vec<(FakeID, Option<SequenceNumber>)>),
    Digest(String),
    Receiving(FakeID, Option<SequenceNumber>),
    Owned(FakeID, Option<SequenceNumber>),
    Shared(SharedObjectMutability, FakeID, Option<SequenceNumber>),
    Withdraw(u64, move_core_types::language_storage::TypeTag),
    CoinReservation(u64, move_core_types::language_storage::TypeTag),
    AllowanceWithdraw(
        u64,
        move_core_types::language_storage::TypeTag,
        SuiAddress,
        FakeID,
    ),
    Seize(
        u64,
        move_core_types::language_storage::TypeTag,
        SuiAddress,
        FakeID,
    ),
}

impl SuiExtraValueArgs {
    fn parse_object_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        let (fake_id, version) = Self::parse_receiving_or_object_value(parser, "object")?;
        Ok(SuiExtraValueArgs::Object(fake_id, version))
    }

    fn parse_receiving_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        let (fake_id, version) = Self::parse_receiving_or_object_value(parser, "receiving")?;
        Ok(SuiExtraValueArgs::Receiving(fake_id, version))
    }

    fn parse_owned_object_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        let (fake_id, version) = Self::parse_receiving_or_object_value(parser, "owned")?;
        Ok(SuiExtraValueArgs::Owned(fake_id, version))
    }

    fn parse_read_shared_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        let (fake_id, version) = Self::parse_receiving_or_object_value(parser, "immshared")?;
        Ok(SuiExtraValueArgs::Shared(
            SharedObjectMutability::Immutable,
            fake_id,
            version,
        ))
    }

    fn parse_mut_shared_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        let (fake_id, version) = Self::parse_receiving_or_object_value(parser, "mutshared")?;
        Ok(SuiExtraValueArgs::Shared(
            SharedObjectMutability::Mutable,
            fake_id,
            version,
        ))
    }

    fn parse_non_exlucsive_write_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        let (fake_id, version) = Self::parse_receiving_or_object_value(parser, "nonexclusive")?;
        Ok(SuiExtraValueArgs::Shared(
            SharedObjectMutability::NonExclusiveWrite,
            fake_id,
            version,
        ))
    }

    fn parse_digest_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        let contents = parser.advance(ValueToken::Ident)?;
        ensure!(contents == "digest");
        parser.advance(ValueToken::LParen)?;
        let package = parser.advance(ValueToken::Ident)?;
        parser.advance(ValueToken::RParen)?;
        Ok(SuiExtraValueArgs::Digest(package.to_owned()))
    }

    fn parse_withdraw_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        let (amount, parsed_type) = Self::parse_typed_amount(parser, "withdraw")?;
        Ok(SuiExtraValueArgs::Withdraw(amount, parsed_type))
    }

    fn parse_coin_reservation_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        let (amount, parsed_type) = Self::parse_typed_amount(parser, "coin_reservation")?;
        Ok(SuiExtraValueArgs::CoinReservation(amount, parsed_type))
    }

    /// Parses `<ident_name><Type>(amount)`.
    fn parse_typed_amount<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
        ident_name: &str,
    ) -> anyhow::Result<(u64, ParsedType)> {
        let contents = parser.advance(ValueToken::Ident)?;
        ensure!(contents == ident_name);

        let type_args = parser.parse_type_args()?;
        let [parsed_type]: [ParsedType; 1] =
            type_args.try_into().map_err(|type_args: Vec<_>| {
                anyhow::anyhow!(
                    "{} expects exactly one type argument, got {}",
                    ident_name,
                    type_args.len()
                )
            })?;

        parser.advance(ValueToken::LParen)?;
        let amount_str = parser.advance(ValueToken::Number)?;
        let (amount, _) = parse_u64(amount_str)?;
        parser.advance(ValueToken::RParen)?;

        Ok((amount, parsed_type))
    }

    fn parse_allowance_withdraw_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        // Format: allowance_withdraw<Type>(amount, @funder, object(N,M))
        let (amount, parsed_type, funder, fake_id) =
            Self::parse_authorized_withdraw(parser, "allowance_withdraw")?;
        Ok(SuiExtraValueArgs::AllowanceWithdraw(
            amount,
            parsed_type,
            funder,
            fake_id,
        ))
    }

    fn parse_seize_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> anyhow::Result<Self> {
        // Format: seize<Type>(amount, @seized_from, object(N,M)), naming the SeizeAuth
        let (amount, parsed_type, seized_from, fake_id) =
            Self::parse_authorized_withdraw(parser, "seize")?;
        Ok(SuiExtraValueArgs::Seize(
            amount,
            parsed_type,
            seized_from,
            fake_id,
        ))
    }

    /// Parses `<ident_name><Type>(amount, @address, object(N,M))`.
    fn parse_authorized_withdraw<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
        ident_name: &str,
    ) -> anyhow::Result<(u64, ParsedType, ParsedAddress, FakeID)> {
        let contents = parser.advance(ValueToken::Ident)?;
        ensure!(contents == ident_name);

        let type_args = parser.parse_type_args()?;
        let [parsed_type]: [ParsedType; 1] =
            type_args.try_into().map_err(|type_args: Vec<_>| {
                anyhow::anyhow!(
                    "{} expects exactly one type argument, got {}",
                    ident_name,
                    type_args.len()
                )
            })?;

        parser.advance(ValueToken::LParen)?;
        let amount_str = parser.advance(ValueToken::Number)?;
        let (amount, _) = parse_u64(amount_str)?;
        parser.advance(ValueToken::Comma)?;
        parser.advance(ValueToken::AtSign)?;
        let address = parser.parse_address()?;
        parser.advance(ValueToken::Comma)?;
        let (fake_id, version) = Self::parse_receiving_or_object_value(parser, "object")?;
        ensure!(
            version.is_none(),
            "{ident_name} does not take an object version"
        );
        parser.advance(ValueToken::RParen)?;

        Ok((amount, parsed_type, address, fake_id))
    }

    fn parse_receiving_or_object_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
        ident_name: &str,
    ) -> anyhow::Result<(FakeID, Option<SequenceNumber>)> {
        let contents = parser.advance(ValueToken::Ident)?;
        ensure!(contents == ident_name);
        parser.advance(ValueToken::LParen)?;
        let i_str = parser.advance(ValueToken::Number)?;
        let (i, _) = parse_u256(i_str)?;
        let fake_id = if let Some(ValueToken::Comma) = parser.peek_tok() {
            parser.advance(ValueToken::Comma)?;
            let j_str = parser.advance(ValueToken::Number)?;
            let (j, _) = parse_u64(j_str)?;
            if i > U256::from(u64::MAX) {
                bail!("Object ID too large")
            }
            FakeID::Enumerated(i.unchecked_as_u64(), j)
        } else {
            let mut u256_bytes = i.to_le_bytes().to_vec();
            u256_bytes.reverse();
            let address: SuiAddress = SuiAddress::from_bytes(&u256_bytes).unwrap();
            FakeID::Known(address.into())
        };
        parser.advance(ValueToken::RParen)?;
        let version = if let Some(ValueToken::AtSign) = parser.peek_tok() {
            parser.advance(ValueToken::AtSign)?;
            let v_str = parser.advance(ValueToken::Number)?;
            let (v, _) = parse_u64(v_str)?;
            Some(SequenceNumber::from_u64(v))
        } else {
            None
        };
        Ok((fake_id, version))
    }
}

impl SuiValue {
    fn assert_move_value(self) -> MoveValue {
        match self {
            SuiValue::MoveValue(v) => v,
            SuiValue::Object(_, _) => panic!("unexpected nested Sui object in args"),
            SuiValue::ObjVec(_) => panic!("unexpected nested Sui object vector in args"),
            SuiValue::Digest(_) => panic!("unexpected nested Sui package digest in args"),
            SuiValue::Receiving(_, _) => panic!("unexpected nested Sui receiving object in args"),
            SuiValue::Owned(_, _) => panic!("unexpected nested Sui owned object in args"),
            SuiValue::Shared(_, _, _) => panic!("unexpected nested Sui shared object in args"),
            SuiValue::Withdraw(_, _) => {
                panic!("unexpected nested Sui withdraw reservation in args")
            }
            SuiValue::CoinReservation(_, _) => {
                panic!("unexpected nested Sui coin reservation in args")
            }
            SuiValue::AllowanceWithdraw(_, _, _, _) => {
                panic!("unexpected nested Sui allowance withdraw reservation in args")
            }
            SuiValue::Seize(_, _, _, _) => {
                panic!("unexpected nested Sui frozen address withdraw reservation in args")
            }
        }
    }

    fn assert_object(self) -> (FakeID, Option<SequenceNumber>) {
        match self {
            SuiValue::MoveValue(_) => panic!("unexpected nested non-object value in args"),
            SuiValue::Object(id, version) => (id, version),
            SuiValue::ObjVec(_) => panic!("unexpected nested Sui object vector in args"),
            SuiValue::Digest(_) => panic!("unexpected nested Sui package digest in args"),
            SuiValue::Receiving(_, _) => panic!("unexpected nested Sui receiving object in args"),
            SuiValue::Owned(_, _) => panic!("unexpected nested Sui owned object in args"),
            SuiValue::Shared(_, _, _) => panic!("unexpected nested Sui shared object in args"),
            SuiValue::Withdraw(_, _) => {
                panic!("unexpected nested Sui withdraw reservation in args")
            }
            SuiValue::CoinReservation(_, _) => {
                panic!("unexpected nested Sui coin reservation in args")
            }
            SuiValue::AllowanceWithdraw(_, _, _, _) => {
                panic!("unexpected nested Sui allowance withdraw reservation in args")
            }
            SuiValue::Seize(_, _, _, _) => {
                panic!("unexpected nested Sui frozen address withdraw reservation in args")
            }
        }
    }

    fn resolve_object(
        fake_id: FakeID,
        version: Option<SequenceNumber>,
        test_adapter: &SuiTestAdapter,
    ) -> anyhow::Result<Object> {
        let id = match test_adapter.fake_to_real_object_id(fake_id) {
            Some(id) => id,
            None => bail!("INVALID TEST. Unknown object, object({})", fake_id),
        };
        let obj_res = if let Some(v) = version {
            sui_types::storage::ObjectStore::get_object_by_key(&*test_adapter.executor, &id, v)
        } else {
            sui_types::storage::ObjectStore::get_object(&*test_adapter.executor, &id)
        };
        let obj = match obj_res {
            Some(obj) => obj,
            None => bail!("INVALID TEST. Could not load object argument {}", id),
        };
        Ok(obj)
    }

    fn receiving_arg(
        fake_id: FakeID,
        version: Option<SequenceNumber>,
        test_adapter: &SuiTestAdapter,
    ) -> anyhow::Result<ObjectArg> {
        let obj = Self::resolve_object(fake_id, version, test_adapter)?;
        Ok(ObjectArg::Receiving(obj.compute_object_reference()))
    }

    fn owned_arg(
        fake_id: FakeID,
        version: Option<SequenceNumber>,
        test_adapter: &SuiTestAdapter,
    ) -> anyhow::Result<ObjectArg> {
        let obj = Self::resolve_object(fake_id, version, test_adapter)?;
        let obj_ref = obj.compute_object_reference();
        Ok(ObjectArg::ImmOrOwnedObject(obj_ref))
    }

    fn shared_arg(
        fake_id: FakeID,
        version: Option<SequenceNumber>,
        test_adapter: &SuiTestAdapter,
        mutability: SharedObjectMutability,
    ) -> anyhow::Result<ObjectArg> {
        let obj = Self::resolve_object(fake_id, version, test_adapter)?;
        let id = obj.id();
        let initial_shared_version = match obj.owner {
            Owner::AddressOwner(_) | Owner::ObjectOwner(_) | Owner::Immutable => {
                SequenceNumber::from_u64(0)
            }
            Owner::Shared {
                initial_shared_version,
            } => initial_shared_version,
            Owner::ConsensusAddressOwner { start_version, .. } => start_version,
            Owner::Party { start_version, .. } => start_version,
        };
        Ok(ObjectArg::SharedObject {
            id,
            initial_shared_version,
            mutability,
        })
    }

    fn object_arg(
        fake_id: FakeID,
        version: Option<SequenceNumber>,
        test_adapter: &SuiTestAdapter,
    ) -> anyhow::Result<ObjectArg> {
        let obj = Self::resolve_object(fake_id, version, test_adapter)?;
        let id = obj.id();
        match obj.owner {
            Owner::Shared {
                initial_shared_version,
            }
            | Owner::ConsensusAddressOwner {
                start_version: initial_shared_version,
                ..
            } => Ok(ObjectArg::SharedObject {
                id,
                initial_shared_version,
                mutability: SharedObjectMutability::Mutable,
            }),
            Owner::Party { .. } => {
                // TODO(Party WIP)
                // We need to know the sender for mutability flag
                todo!("Party WIP")
            }
            Owner::AddressOwner(_) | Owner::ObjectOwner(_) | Owner::Immutable => {
                let obj_ref = obj.compute_object_reference();
                Ok(ObjectArg::ImmOrOwnedObject(obj_ref))
            }
        }
    }

    pub(crate) fn into_call_arg(
        self,
        test_adapter: &SuiTestAdapter,
        sender: SuiAddress,
    ) -> anyhow::Result<CallArg> {
        Ok(match self {
            SuiValue::Object(fake_id, version) => {
                CallArg::Object(Self::object_arg(fake_id, version, test_adapter)?)
            }
            SuiValue::MoveValue(v) => CallArg::Pure(v.simple_serialize().unwrap()),
            SuiValue::Receiving(fake_id, version) => {
                CallArg::Object(Self::receiving_arg(fake_id, version, test_adapter)?)
            }
            SuiValue::Owned(fake_id, version) => {
                CallArg::Object(Self::owned_arg(fake_id, version, test_adapter)?)
            }
            SuiValue::Shared(mutability, fake_id, version) => CallArg::Object(Self::shared_arg(
                fake_id,
                version,
                test_adapter,
                mutability,
            )?),
            SuiValue::ObjVec(_) => bail!("obj vec is not supported as an input"),
            SuiValue::Digest(pkg) => {
                let pkg = Symbol::from(pkg);
                let Some(staged) = test_adapter.staged_modules.get(&pkg) else {
                    bail!("Unbound staged package '{pkg}'")
                };
                CallArg::Pure(bcs::to_bytes(&staged.digest).unwrap())
            }
            SuiValue::Withdraw(amount, type_tag) => {
                // Check if the type is Balance<T> and extract the inner type T
                // For now, we only support Balance type for withdraw
                let inner_type =
                    Balance::maybe_get_balance_type_param(&type_tag).ok_or_else(|| {
                        anyhow::anyhow!(
                            "Withdraw only supports Balance<T> types, got: {}",
                            type_tag
                        )
                    })?;
                CallArg::FundsWithdrawal(FundsWithdrawalArg::balance_from_sender(
                    amount, inner_type,
                ))
            }
            SuiValue::CoinReservation(amount, type_tag) => {
                let accumulator_obj_id = *AccumulatorValue::get_field_id(sender, &type_tag)
                    .map_err(|e| anyhow::anyhow!("Failed to compute accumulator object ID: {e}"))?
                    .inner();
                let epoch = test_adapter.get_latest_epoch_id().unwrap_or(0);
                let object_ref = ParsedObjectRefWithdrawal::new(accumulator_obj_id, epoch, amount)
                    .encode(SequenceNumber::new(), test_adapter.get_chain_identifier());
                CallArg::Object(ObjectArg::ImmOrOwnedObject(object_ref))
            }
            SuiValue::AllowanceWithdraw(amount, type_tag, funder, fake_id) => {
                let inner_type =
                    Balance::maybe_get_balance_type_param(&type_tag).ok_or_else(|| {
                        anyhow::anyhow!(
                            "allowance_withdraw only supports Balance<T> types, got: {}",
                            type_tag
                        )
                    })?;
                let allowance = Self::resolve_object(fake_id, None, test_adapter)?.id();
                CallArg::FundsWithdrawal(FundsWithdrawalArg::balance_from_allowance(
                    amount, inner_type, funder, allowance,
                ))
            }
            SuiValue::Seize(amount, type_tag, seized_from, fake_id) => {
                let inner_type =
                    Balance::maybe_get_balance_type_param(&type_tag).ok_or_else(|| {
                        anyhow::anyhow!("seize only supports Balance<T> types, got: {}", type_tag)
                    })?;
                let seize_auth = match test_adapter.fake_to_real_object_id(fake_id) {
                    Some(id) => id,
                    None => bail!("INVALID TEST. Unknown object, object({})", fake_id),
                };
                CallArg::FundsWithdrawal(FundsWithdrawalArg::balance_from_frozen_address(
                    amount,
                    inner_type,
                    seized_from,
                    seize_auth,
                ))
            }
        })
    }

    pub(crate) fn into_argument(
        self,
        builder: &mut ProgrammableTransactionBuilder,
        test_adapter: &SuiTestAdapter,
        sender: SuiAddress,
    ) -> anyhow::Result<Argument> {
        match self {
            SuiValue::ObjVec(vec) => builder.make_obj_vec(
                vec.iter()
                    .map(|(fake_id, version)| Self::object_arg(*fake_id, *version, test_adapter))
                    .collect::<Result<Vec<ObjectArg>, _>>()?,
            ),
            value => {
                let call_arg = value.into_call_arg(test_adapter, sender)?;
                builder.input(call_arg)
            }
        }
    }
}

impl ParsableValue for SuiExtraValueArgs {
    type ConcreteValue = SuiValue;

    fn parse_value<'a, I: Iterator<Item = (ValueToken, &'a str)>>(
        parser: &mut MoveCLParser<'a, ValueToken, I>,
    ) -> Option<anyhow::Result<Self>> {
        match parser.peek()? {
            (ValueToken::Ident, "object") => Some(Self::parse_object_value(parser)),
            (ValueToken::Ident, "digest") => Some(Self::parse_digest_value(parser)),
            (ValueToken::Ident, "receiving") => Some(Self::parse_receiving_value(parser)),
            (ValueToken::Ident, "owned") => Some(Self::parse_owned_object_value(parser)),
            (ValueToken::Ident, "mutshared") => Some(Self::parse_mut_shared_value(parser)),
            (ValueToken::Ident, "immshared") => Some(Self::parse_read_shared_value(parser)),
            (ValueToken::Ident, "nonexclusive") => {
                Some(Self::parse_non_exlucsive_write_value(parser))
            }
            (ValueToken::Ident, "withdraw") => Some(Self::parse_withdraw_value(parser)),
            (ValueToken::Ident, "coin_reservation") => {
                Some(Self::parse_coin_reservation_value(parser))
            }
            (ValueToken::Ident, "allowance_withdraw") => {
                Some(Self::parse_allowance_withdraw_value(parser))
            }
            (ValueToken::Ident, "seize") => Some(Self::parse_seize_value(parser)),
            _ => None,
        }
    }

    fn move_value_into_concrete(v: MoveValue) -> anyhow::Result<Self::ConcreteValue> {
        Ok(SuiValue::MoveValue(v))
    }

    fn concrete_vector(elems: Vec<Self::ConcreteValue>) -> anyhow::Result<Self::ConcreteValue> {
        if !elems.is_empty() && matches!(elems[0], SuiValue::Object(_, _)) {
            Ok(SuiValue::ObjVec(
                elems.into_iter().map(SuiValue::assert_object).collect(),
            ))
        } else {
            Ok(SuiValue::MoveValue(MoveValue::Vector(
                elems.into_iter().map(SuiValue::assert_move_value).collect(),
            )))
        }
    }

    fn concrete_struct(values: Vec<Self::ConcreteValue>) -> anyhow::Result<Self::ConcreteValue> {
        Ok(SuiValue::MoveValue(MoveValue::Struct(MoveStruct(
            values.into_iter().map(|v| v.assert_move_value()).collect(),
        ))))
    }

    fn into_concrete_value(
        self,
        mapping: &impl Fn(&str) -> Option<move_core_types::account_address::AccountAddress>,
    ) -> anyhow::Result<Self::ConcreteValue> {
        match self {
            SuiExtraValueArgs::Object(id, version) => Ok(SuiValue::Object(id, version)),
            SuiExtraValueArgs::Digest(pkg) => Ok(SuiValue::Digest(pkg)),
            SuiExtraValueArgs::Receiving(id, version) => Ok(SuiValue::Receiving(id, version)),
            SuiExtraValueArgs::Owned(id, version) => Ok(SuiValue::Owned(id, version)),
            SuiExtraValueArgs::Shared(mutability, id, version) => {
                Ok(SuiValue::Shared(mutability, id, version))
            }
            SuiExtraValueArgs::Withdraw(amount, parsed_type) => {
                let type_tag = parsed_type.into_type_tag(mapping)?;
                Ok(SuiValue::Withdraw(amount, type_tag))
            }
            SuiExtraValueArgs::CoinReservation(amount, parsed_type) => {
                let type_tag = parsed_type.into_type_tag(mapping)?;
                Ok(SuiValue::CoinReservation(amount, type_tag))
            }
            SuiExtraValueArgs::AllowanceWithdraw(amount, parsed_type, funder, id) => {
                let type_tag = parsed_type.into_type_tag(mapping)?;
                let funder: SuiAddress = funder.into_account_address(&|s| mapping(s))?.into();
                Ok(SuiValue::AllowanceWithdraw(amount, type_tag, funder, id))
            }
            SuiExtraValueArgs::Seize(amount, parsed_type, seized_from, id) => {
                let type_tag = parsed_type.into_type_tag(mapping)?;
                let seized_from: SuiAddress =
                    seized_from.into_account_address(&|s| mapping(s))?.into();
                Ok(SuiValue::Seize(amount, type_tag, seized_from, id))
            }
        }
    }
}

fn parse_fake_id(s: &str) -> anyhow::Result<FakeID> {
    Ok(if let Some((s1, s2)) = s.split_once(',') {
        let (i, _) = parse_u64(s1)?;
        let (j, _) = parse_u64(s2)?;
        FakeID::Enumerated(i, j)
    } else {
        let (i, _) = parse_u256(s)?;
        let mut u256_bytes = i.to_le_bytes().to_vec();
        u256_bytes.reverse();
        let address: SuiAddress = SuiAddress::from_bytes(&u256_bytes).unwrap();
        FakeID::Known(address.into())
    })
}

fn parse_policy(x: &str) -> anyhow::Result<u8> {
    Ok(match x {
        "compatible" => UpgradePolicy::COMPATIBLE,
        "additive" => UpgradePolicy::ADDITIVE,
        "dep_only" => UpgradePolicy::DEP_ONLY,
        _ => bail!(
            "Invalid upgrade policy {x}. Policy must be one of 'compatible', 'additive', or 'dep_only'"
        ),
    })
}
