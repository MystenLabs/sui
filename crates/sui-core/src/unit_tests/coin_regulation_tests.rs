// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::authority::AuthorityState;
use crate::authority::authority_test_utils::{
    execute_from_consensus, submit_and_execute_with_error, submit_and_execute_with_options,
    vote_transaction,
};
use crate::authority::move_integration_tests::build_and_try_publish_test_package;
use crate::authority::test_authority_builder::TestAuthorityBuilder;
use move_binary_format::errors::VMError;
use move_core_types::ident_str;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::{StructTag, TypeTag};
use move_core_types::vm_status::StatusCode;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::sync::Arc;
use sui_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use sui_types::base_types::{MoveObjectType, ObjectID, ObjectRef, SuiAddress};
use sui_types::coin_regulation::{
    CoinTypeKey, CoinTypeState, FreezeListField, FrozenAddressKey, FrozenAddressState, SeizeAuth,
    UnfreezeLock,
};
use sui_types::collection_types::VecSet;
use sui_types::crypto::{AccountKeyPair, get_account_key_pair};
use sui_types::digests::TransactionDigest;
use sui_types::effects::{TransactionEffects, TransactionEffectsAPI};
use sui_types::error::{
    SuiError, SuiErrorKind, SuiResult, UserInputError, VMMemoryLimitExceededSubStatusCode,
};
use sui_types::executable_transaction::VerifiedExecutableTransaction;
use sui_types::execution_status::ExecutionErrorKind;
use sui_types::gas::minimum_gas_budget;
use sui_types::id::UID;
use sui_types::object::{MoveObject, OBJECT_START_VERSION, Object, Owner};
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::transaction::{
    Argument, CheckedInputObjects, Command, FundsWithdrawalArg, ObjectArg, SharedObjectMutability,
    TEST_ONLY_GAS_UNIT_FOR_GENERIC, TEST_ONLY_GAS_UNIT_FOR_PUBLISH, Transaction, TransactionData,
    TransactionDataAPI,
};
use sui_types::{
    MoveTypeTagTrait, SUI_COIN_REGISTRY_OBJECT_ID, SUI_DENY_LIST_OBJECT_ID,
    SUI_FRAMEWORK_PACKAGE_ID, SUI_FREEZE_LIST_OBJECT_ID,
};

struct TestEnv {
    authority: Arc<AuthorityState>,
    issuer: SuiAddress,
    issuer_key: AccountKeyPair,
    issuer_gas: ObjectID,
    user: SuiAddress,
    user_key: AccountKeyPair,
    package_id: ObjectID,
    /// The `DenyCapV2`, and after migration the `ComplianceCap` with the same ID.
    cap: ObjectID,
    metadata: ObjectID,
    coins: Vec<ObjectID>,
    plain_coin: ObjectID,
}

impl TestEnv {
    /// Publishes a regulated coin and an unregulated coin owned by the issuer, and migrates the
    /// regulated coin to the FreezeList when `enable_coin_regulation` is set.
    async fn new(enable_coin_regulation: bool) -> Self {
        Self::with_read_limits(enable_coin_regulation, None).await
    }

    /// `read_limits`, if given, overrides the (type, address) FreezeList read limits.
    async fn with_read_limits(
        enable_coin_regulation: bool,
        read_limits: Option<(u64, u64)>,
    ) -> Self {
        let (issuer, issuer_key) = get_account_key_pair();
        let (user, user_key) = get_account_key_pair();
        let issuer_gas = Object::with_owner_for_testing(issuer);
        let issuer_gas_id = issuer_gas.id();

        let mut protocol_config =
            ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        protocol_config.set_enable_accumulators_for_testing(true);
        protocol_config.set_enable_coin_regulation_for_testing(enable_coin_regulation);
        if let Some((max_type_reads, max_address_reads)) = read_limits {
            protocol_config.set_max_freeze_list_type_reads_for_testing(max_type_reads);
            protocol_config.set_max_freeze_list_address_reads_for_testing(max_address_reads);
        }

        let authority = TestAuthorityBuilder::new()
            .with_starting_objects(&[issuer_gas])
            .with_protocol_config(protocol_config)
            .build()
            .await;
        let rgp = authority.reference_gas_price_for_testing().unwrap();
        let (_, effects) = build_and_try_publish_test_package(
            &authority,
            &issuer,
            &issuer_key,
            &issuer_gas_id,
            "coin_regulation",
            TEST_ONLY_GAS_UNIT_FOR_PUBLISH * rgp,
            rgp,
            false,
        )
        .await;
        let effects = effects.into_data();
        assert!(effects.status().is_ok(), "{:?}", effects.status());
        authority
            .settle_accumulator_for_testing(std::slice::from_ref(&effects), None)
            .await;

        let mut package_id = None;
        let mut cap = None;
        let mut metadata = None;
        let mut coins = vec![];
        let mut plain_coin = None;
        for (oref, _) in effects.created() {
            let object = authority.get_object(&oref.0).unwrap();
            if object.is_package() {
                package_id = Some(object.id());
                continue;
            }
            let type_ = object.type_().unwrap();
            if type_.is_coin_deny_cap_v2() {
                cap = Some(object.id());
            } else if type_.is_coin_metadata()
                && matches!(
                    &object.struct_tag().unwrap().type_params[0],
                    TypeTag::Struct(t) if t.name.as_str() == "REGULATED_COIN"
                )
            {
                metadata = Some(object.id());
            } else if let Some(TypeTag::Struct(coin_type)) = object.coin_type_maybe() {
                match coin_type.name.as_str() {
                    "REGULATED_COIN" => coins.push(object.id()),
                    "PLAIN_COIN" => plain_coin = Some(object.id()),
                    _ => (),
                }
            }
        }
        assert_eq!(coins.len(), 2);

        let env = Self {
            authority,
            issuer,
            issuer_key,
            issuer_gas: issuer_gas_id,
            user,
            user_key,
            package_id: package_id.unwrap(),
            cap: cap.unwrap(),
            metadata: metadata.unwrap(),
            coins,
            plain_coin: plain_coin.unwrap(),
        };
        if enable_coin_regulation {
            env.migrate().await;
        }
        env
    }

    fn coin_type(&self) -> TypeTag {
        TypeTag::Struct(Box::new(StructTag {
            address: self.package_id.into(),
            module: ident_str!("regulated_coin").to_owned(),
            name: ident_str!("REGULATED_COIN").to_owned(),
            type_params: vec![],
        }))
    }

    fn coin_type_name(&self) -> String {
        self.coin_type().to_canonical_string(false)
    }

    fn object_ref(&self, id: &ObjectID) -> ObjectRef {
        self.authority
            .get_object(id)
            .unwrap()
            .compute_object_reference()
    }

    fn system_object_arg(&self, id: ObjectID) -> ObjectArg {
        let Owner::Shared {
            initial_shared_version,
        } = self.authority.get_object(&id).unwrap().owner
        else {
            panic!("{id} is not shared");
        };
        ObjectArg::SharedObject {
            id,
            initial_shared_version,
            mutability: SharedObjectMutability::Mutable,
        }
    }

    fn issuer_tx(&self, ptb: ProgrammableTransactionBuilder) -> Transaction {
        let rgp = self.authority.reference_gas_price_for_testing().unwrap();
        let mutable_system_object_input_charge = self
            .authority
            .epoch_store_for_testing()
            .protocol_config()
            .mutable_system_object_input_charge_as_option()
            .unwrap_or_default();
        let data = TransactionData::new_programmable(
            self.issuer,
            vec![self.object_ref(&self.issuer_gas)],
            ptb.finish(),
            (TEST_ONLY_GAS_UNIT_FOR_GENERIC * rgp)
                .saturating_add(mutable_system_object_input_charge),
            rgp,
        );
        Transaction::from_data_and_signer(data, vec![&self.issuer_key])
    }

    async fn execute(&self, tx: Transaction) -> TransactionEffects {
        let (_, effects) = submit_and_execute_with_options(&self.authority, None, tx)
            .await
            .unwrap();
        let effects = effects.into_data();
        assert!(effects.status().is_ok(), "{:?}", effects.status());
        effects
    }

    fn regulation_call(
        &self,
        ptb: &mut ProgrammableTransactionBuilder,
        function: &str,
        mut args: Vec<Argument>,
    ) -> Argument {
        let freeze_list = ptb
            .obj(self.system_object_arg(SUI_FREEZE_LIST_OBJECT_ID))
            .unwrap();
        let cap = ptb
            .obj(ObjectArg::ImmOrOwnedObject(self.object_ref(&self.cap)))
            .unwrap();
        args.splice(0..0, [freeze_list, cap]);
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_regulation").to_owned(),
            Identifier::new(function).unwrap(),
            vec![self.coin_type()],
            args,
        )
    }

    /// Registers the legacy coin's `Currency` and migrates its `DenyCapV2` through it.
    async fn migrate(&self) {
        let mut ptb = ProgrammableTransactionBuilder::new();
        let registry = ptb
            .obj(self.system_object_arg(SUI_COIN_REGISTRY_OBJECT_ID))
            .unwrap();
        let metadata = ptb
            .obj(ObjectArg::ImmOrOwnedObject(self.object_ref(&self.metadata)))
            .unwrap();
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_registry").to_owned(),
            ident_str!("migrate_legacy_metadata").to_owned(),
            vec![self.coin_type()],
            vec![registry, metadata],
        );
        let effects = self.execute(self.issuer_tx(ptb)).await;
        let (currency, _) = effects
            .created()
            .into_iter()
            .find(|(_, owner)| owner.is_shared())
            .unwrap();

        let mut ptb = ProgrammableTransactionBuilder::new();
        let currency = ptb.obj(self.system_object_arg(currency.0)).unwrap();
        let freeze_list = ptb
            .obj(self.system_object_arg(SUI_FREEZE_LIST_OBJECT_ID))
            .unwrap();
        let deny_list = ptb
            .obj(self.system_object_arg(SUI_DENY_LIST_OBJECT_ID))
            .unwrap();
        let cap = ptb
            .obj(ObjectArg::ImmOrOwnedObject(self.object_ref(&self.cap)))
            .unwrap();
        let addresses = ptb.pure(Vec::<SuiAddress>::new()).unwrap();
        let compliance_cap = ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_registry").to_owned(),
            ident_str!("migrate_to_compliance_cap").to_owned(),
            vec![self.coin_type()],
            vec![currency, freeze_list, deny_list, cap, addresses],
        );
        ptb.transfer_arg(self.issuer, compliance_cap);
        self.execute(self.issuer_tx(ptb)).await;
    }

    async fn freeze(&self, addr: SuiAddress) {
        let mut ptb = ProgrammableTransactionBuilder::new();
        let addr = ptb.pure(addr).unwrap();
        self.regulation_call(&mut ptb, "freeze_address", vec![addr]);
        self.execute(self.issuer_tx(ptb)).await;
    }

    async fn pause(&self) {
        let mut ptb = ProgrammableTransactionBuilder::new();
        self.regulation_call(&mut ptb, "enable_global_pause", vec![]);
        self.execute(self.issuer_tx(ptb)).await;
    }

    /// Issues a `SeizeAuth` for `frozen` to the issuer.
    async fn issue_seize_auth(&self, frozen: SuiAddress) -> ObjectID {
        let mut ptb = ProgrammableTransactionBuilder::new();
        let frozen = ptb.pure(frozen).unwrap();
        let auth = self.regulation_call(&mut ptb, "issue_seize_auth", vec![frozen]);
        let recipient = ptb.pure(self.issuer).unwrap();
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_regulation").to_owned(),
            ident_str!("transfer_seize_auth").to_owned(),
            vec![self.coin_type()],
            vec![auth, recipient],
        );
        let effects = self.execute(self.issuer_tx(ptb)).await;
        effects
            .created()
            .into_iter()
            .map(|(oref, _)| oref.0)
            .find(|id| {
                let object = self.authority.get_object(id).unwrap();
                object
                    .struct_tag()
                    .is_some_and(|tag| tag.name.as_str() == "SeizeAuth")
            })
            .unwrap()
    }

    /// The issuer transfers `object` to `recipient`, with `extra` as additional unused inputs.
    fn transfer_tx(
        &self,
        object: ObjectID,
        recipient: SuiAddress,
        extra: &[ObjectID],
    ) -> Transaction {
        let mut ptb = ProgrammableTransactionBuilder::new();
        let object = ptb
            .obj(ObjectArg::ImmOrOwnedObject(self.object_ref(&object)))
            .unwrap();
        for id in extra {
            ptb.obj(ObjectArg::ImmOrOwnedObject(self.object_ref(id)))
                .unwrap();
        }
        ptb.transfer_arg(recipient, object);
        self.issuer_tx(ptb)
    }

    /// The pre-execution charge of a mutable FreezeList input.
    fn mutable_freeze_list_charge(&self) -> u64 {
        self.authority
            .epoch_store_for_testing()
            .protocol_config()
            .mutable_system_object_input_charge()
    }

    /// The smallest budget signing accepts with a mutable FreezeList input: the charge plus the
    /// minimum budget.
    fn mutable_freeze_list_min_budget(&self) -> u64 {
        let rgp = self.authority.reference_gas_price_for_testing().unwrap();
        let epoch_store = self.authority.epoch_store_for_testing();
        minimum_gas_budget(epoch_store.protocol_config(), rgp) + self.mutable_freeze_list_charge()
    }

    /// The issuer transfers the plain coin to the user, with the FreezeList as an unused mutable
    /// input.
    fn mutable_freeze_list_tx(&self, budget: u64) -> Transaction {
        let rgp = self.authority.reference_gas_price_for_testing().unwrap();
        let mut ptb = ProgrammableTransactionBuilder::new();
        ptb.obj(self.system_object_arg(SUI_FREEZE_LIST_OBJECT_ID))
            .unwrap();
        let coin = ptb
            .obj(ObjectArg::ImmOrOwnedObject(
                self.object_ref(&self.plain_coin),
            ))
            .unwrap();
        ptb.transfer_arg(self.user, coin);
        let data = TransactionData::new_programmable(
            self.issuer,
            vec![self.object_ref(&self.issuer_gas)],
            ptb.finish(),
            budget,
            rgp,
        );
        Transaction::from_data_and_signer(data, vec![&self.issuer_key])
    }
}

fn expect_user_input_error(result: Result<impl std::fmt::Debug, SuiError>) -> UserInputError {
    match result.expect_err("signing should fail").into_inner() {
        SuiErrorKind::UserInputError { error } => error,
        other => panic!("unexpected error: {other:?}"),
    }
}

fn assert_denied(env: &TestEnv, tx: Transaction, address: SuiAddress) {
    assert_eq!(
        expect_user_input_error(vote_transaction(&env.authority, tx)),
        UserInputError::AddressDeniedForCoin {
            address,
            coin_type: env.coin_type_name(),
        }
    );
}

#[tokio::test]
async fn test_frozen_sender_rejected() {
    let env = TestEnv::new(true).await;
    vote_transaction(&env.authority, env.transfer_tx(env.coins[0], env.user, &[])).unwrap();
    env.freeze(env.issuer).await;
    assert_denied(
        &env,
        env.transfer_tx(env.coins[0], env.user, &[]),
        env.issuer,
    );
}

/// The issuer's transfer of a regulated coin to the user, with an uninvolved address frozen for the
/// coin type. Signing and execution each make 2 type reads: one to filter the deny list and one for
/// the coin type's state. Signing makes 3 address reads, for the issuer, the coin, and the gas coin.
/// Execution also reads the recipient: 4 address reads.
async fn transfer_with_read_limits(
    max_type_reads: u64,
    max_address_reads: u64,
) -> (TestEnv, Transaction) {
    let env = TestEnv::with_read_limits(true, Some((max_type_reads, max_address_reads))).await;
    env.freeze(SuiAddress::random_for_testing_only()).await;
    let tx = env.transfer_tx(env.coins[0], env.user, &[]);
    (env, tx)
}

fn assert_read_limit_at_signing(env: &TestEnv, tx: Transaction, kind: &str, max_reads: u64) {
    assert_eq!(
        expect_user_input_error(vote_transaction(&env.authority, tx)),
        UserInputError::SizeLimitExceeded {
            limit: format!("maximum FreezeList {kind} reads in a transaction"),
            value: max_reads.to_string(),
        }
    );
}

/// Setup's publish touches both of the package's coin types, so no transaction here makes more type
/// reads at signing than setup makes in execution. The limit is checked on the counter itself.
#[tokio::test]
async fn test_freeze_list_type_read_limit_at_signing() {
    let (env, tx) = transfer_with_read_limits(5, 5_000).await;
    vote_transaction(&env.authority, tx).unwrap();

    let epoch_store = env.authority.epoch_store_for_testing();
    let mut total = 0;
    AuthorityState::add_freeze_list_type_reads(&epoch_store, &mut total, 4).unwrap();
    assert_eq!(
        expect_user_input_error(AuthorityState::add_freeze_list_type_reads(
            &epoch_store,
            &mut total,
            1
        )),
        UserInputError::SizeLimitExceeded {
            limit: "maximum FreezeList coin type reads in a transaction".to_string(),
            value: "5".to_string(),
        }
    );
}

#[tokio::test]
async fn test_freeze_list_address_read_limit_at_signing() {
    let (env, tx) = transfer_with_read_limits(1_000, 4).await;
    vote_transaction(&env.authority, tx).unwrap();

    let (env, tx) = transfer_with_read_limits(1_000, 3).await;
    assert_read_limit_at_signing(&env, tx, "address", 3);
}

#[tokio::test]
async fn test_freeze_list_address_read_limit_at_execution() {
    let (env, tx) = transfer_with_read_limits(1_000, 5).await;
    env.execute(tx).await;

    let (env, tx) = transfer_with_read_limits(1_000, 4).await;
    let (_, effects, error) = submit_and_execute_with_error(&env.authority, None, tx)
        .await
        .unwrap();
    assert!(!effects.data().status().is_ok());
    let error = error.unwrap();
    let vm_error = error
        .source()
        .as_ref()
        .unwrap()
        .downcast_ref::<VMError>()
        .unwrap();
    assert_eq!(vm_error.major_status(), StatusCode::MEMORY_LIMIT_EXCEEDED);
    assert_eq!(
        vm_error.sub_status(),
        Some(VMMemoryLimitExceededSubStatusCode::FREEZE_LIST_ADDRESS_READ_LIMIT_EXCEEDED as u64)
    );
}

#[tokio::test]
async fn test_frozen_sponsor_rejected() {
    let env = TestEnv::new(true).await;
    env.execute(env.transfer_tx(env.coins[0], env.user, &[]))
        .await;
    env.freeze(env.issuer).await;

    let mut ptb = ProgrammableTransactionBuilder::new();
    let coin = ptb
        .obj(ObjectArg::ImmOrOwnedObject(env.object_ref(&env.coins[0])))
        .unwrap();
    ptb.transfer_arg(env.user, coin);
    let rgp = env.authority.reference_gas_price_for_testing().unwrap();
    let data = TransactionData::new_programmable_allow_sponsor(
        env.user,
        vec![env.object_ref(&env.issuer_gas)],
        ptb.finish(),
        TEST_ONLY_GAS_UNIT_FOR_GENERIC * rgp,
        rgp,
        env.issuer,
    );
    let tx = Transaction::from_data_and_signer(data, vec![&env.user_key, &env.issuer_key]);
    assert_denied(&env, tx, env.issuer);
}

#[tokio::test]
async fn test_frozen_coin_id_rejected() {
    let env = TestEnv::new(true).await;
    env.freeze(env.coins[0].into()).await;
    assert_denied(
        &env,
        env.transfer_tx(env.coins[0], env.user, &[]),
        env.coins[0].into(),
    );
    vote_transaction(&env.authority, env.transfer_tx(env.coins[1], env.user, &[])).unwrap();
}

#[tokio::test]
async fn test_frozen_coin_owner_rejected() {
    let env = TestEnv::new(true).await;
    let parent: SuiAddress = env.cap.into();
    env.execute(env.transfer_tx(env.coins[0], parent, &[]))
        .await;
    env.freeze(parent).await;

    let mut ptb = ProgrammableTransactionBuilder::new();
    let cap = ptb
        .obj(ObjectArg::ImmOrOwnedObject(env.object_ref(&env.cap)))
        .unwrap();
    ptb.obj(ObjectArg::Receiving(env.object_ref(&env.coins[0])))
        .unwrap();
    ptb.transfer_arg(env.issuer, cap);
    assert_denied(&env, env.issuer_tx(ptb), parent);
}

#[tokio::test]
async fn test_frozen_withdrawal_funder_rejected() {
    let env = TestEnv::new(true).await;
    env.freeze(env.issuer).await;

    let mut ptb = ProgrammableTransactionBuilder::new();
    let withdrawal = ptb
        .funds_withdrawal(FundsWithdrawalArg::balance_from_sender(1, env.coin_type()))
        .unwrap();
    let balance = ptb.programmable_move_call(
        SUI_FRAMEWORK_PACKAGE_ID,
        ident_str!("balance").to_owned(),
        ident_str!("redeem_funds").to_owned(),
        vec![env.coin_type()],
        vec![withdrawal],
    );
    let recipient = ptb.pure(env.user).unwrap();
    ptb.programmable_move_call(
        SUI_FRAMEWORK_PACKAGE_ID,
        ident_str!("balance").to_owned(),
        ident_str!("send_funds").to_owned(),
        vec![env.coin_type()],
        vec![balance, recipient],
    );
    assert_denied(&env, env.issuer_tx(ptb), env.issuer);
}

#[tokio::test]
async fn test_paused_coin_rejected() {
    let env = TestEnv::new(true).await;
    env.pause().await;
    assert_eq!(
        expect_user_input_error(vote_transaction(
            &env.authority,
            env.transfer_tx(env.coins[0], env.user, &[]),
        )),
        UserInputError::CoinTypeGlobalPause {
            coin_type: env.coin_type_name(),
        }
    );
}

#[tokio::test]
async fn test_seize_auth_does_not_exempt_its_sender() {
    let env = TestEnv::new(true).await;
    env.freeze(env.issuer).await;
    let seize_auth = env.issue_seize_auth(env.issuer).await;
    env.authority.reconfigure_for_testing().await;
    assert_denied(
        &env,
        env.transfer_tx(env.coins[0], env.user, &[seize_auth]),
        env.issuer,
    );
}

impl TestEnv {
    /// Sends `coin` to the address balance of `recipient`.
    async fn send_funds(&self, coin: ObjectID, recipient: SuiAddress) {
        let mut ptb = ProgrammableTransactionBuilder::new();
        let coin = ptb
            .obj(ObjectArg::ImmOrOwnedObject(self.object_ref(&coin)))
            .unwrap();
        let recipient = ptb.pure(recipient).unwrap();
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin").to_owned(),
            ident_str!("send_funds").to_owned(),
            vec![self.coin_type()],
            vec![coin, recipient],
        );
        let effects = self.execute(self.issuer_tx(ptb)).await;
        self.authority
            .settle_accumulator_for_testing(&[effects], None)
            .await;
    }

    /// The issuer seizes 1 from the address balance of `frozen` into its own.
    fn seize_funds_tx(&self, frozen: SuiAddress, seize_auth: ObjectID) -> Transaction {
        let mut ptb = ProgrammableTransactionBuilder::new();
        let withdrawal = ptb
            .funds_withdrawal(FundsWithdrawalArg::balance_from_frozen_address(
                1,
                self.coin_type(),
                frozen,
                seize_auth,
            ))
            .unwrap();
        ptb.obj(ObjectArg::ImmOrOwnedObject(self.object_ref(&seize_auth)))
            .unwrap();
        let balance = ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("balance").to_owned(),
            ident_str!("redeem_funds").to_owned(),
            vec![self.coin_type()],
            vec![withdrawal],
        );
        let recipient = ptb.pure(self.issuer).unwrap();
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("balance").to_owned(),
            ident_str!("send_funds").to_owned(),
            vec![self.coin_type()],
            vec![balance, recipient],
        );
        self.issuer_tx(ptb)
    }
}

#[tokio::test]
async fn test_frozen_address_withdrawal_requires_later_epoch() {
    let env = TestEnv::new(true).await;
    env.send_funds(env.coins[0], env.user).await;
    env.freeze(env.user).await;
    let seize_auth = env.issue_seize_auth(env.user).await;

    let error = expect_user_input_error(vote_transaction(
        &env.authority,
        env.seize_funds_tx(env.user, seize_auth),
    ));
    assert!(
        error
            .to_string()
            .contains("so it cannot be used before a later epoch"),
        "{error}"
    );

    env.authority.reconfigure_for_testing().await;
    env.execute(env.seize_funds_tx(env.user, seize_auth)).await;
}

#[tokio::test]
async fn test_frozen_address_withdrawal_is_exempt() {
    let env = TestEnv::new(true).await;
    let frozen: SuiAddress = env.coins[1].into();
    env.send_funds(env.coins[0], frozen).await;
    env.freeze(frozen).await;
    let seize_auth = env.issue_seize_auth(frozen).await;
    env.authority.reconfigure_for_testing().await;

    vote_transaction(&env.authority, env.seize_funds_tx(frozen, seize_auth)).unwrap();
}

/// The issuer splits 1 from `coin` (owned by the user) or, with `transfer`, also transfers it to
/// the issuer, with `extra` as additional inputs.
fn seize_coin_tx(env: &TestEnv, coin: ObjectID, transfer: bool, extra: &[ObjectID]) -> Transaction {
    let mut ptb = ProgrammableTransactionBuilder::new();
    let coin = ptb
        .obj(ObjectArg::ImmOrOwnedObject(env.object_ref(&coin)))
        .unwrap();
    for id in extra {
        ptb.obj(ObjectArg::ImmOrOwnedObject(env.object_ref(id)))
            .unwrap();
    }
    let amount = ptb.pure(1u64).unwrap();
    let split = ptb.command(Command::SplitCoins(coin, vec![amount]));
    ptb.transfer_arg(env.issuer, split);
    if transfer {
        ptb.transfer_arg(env.issuer, coin);
    }
    env.issuer_tx(ptb)
}

#[tokio::test]
async fn test_seize_auth_authorizes_frozen_coin_input() {
    let env = TestEnv::new(true).await;
    let coin = env.coins[0];
    env.execute(env.transfer_tx(coin, env.user, &[])).await;
    env.freeze(env.user).await;

    let error = expect_user_input_error(vote_transaction(
        &env.authority,
        seize_coin_tx(&env, coin, false, &[]),
    ));
    assert!(
        matches!(error, UserInputError::IncorrectUserSignature { .. }),
        "{error:?}"
    );

    let seize_auth = env.issue_seize_auth(env.user).await;
    let error = expect_user_input_error(vote_transaction(
        &env.authority,
        seize_coin_tx(&env, coin, false, &[seize_auth]),
    ));
    assert!(
        matches!(error, UserInputError::IncorrectUserSignature { .. }),
        "{error:?}"
    );

    env.authority.reconfigure_for_testing().await;
    let value_before = env
        .authority
        .get_object(&coin)
        .unwrap()
        .get_coin_value_unsafe();
    env.execute(seize_coin_tx(&env, coin, false, &[seize_auth]))
        .await;
    let after = env.authority.get_object(&coin).unwrap();
    assert_eq!(after.owner, Owner::AddressOwner(env.user));
    assert_eq!(after.get_coin_value_unsafe(), value_before - 1);

    env.execute(seize_coin_tx(&env, coin, true, &[seize_auth]))
        .await;
    let after = env.authority.get_object(&coin).unwrap();
    assert_eq!(after.owner, Owner::AddressOwner(env.issuer));
}

#[tokio::test]
async fn test_seize_auth_for_other_address_does_not_authorize_coin_input() {
    let env = TestEnv::new(true).await;
    let coin = env.coins[0];
    env.execute(env.transfer_tx(coin, env.user, &[])).await;
    env.freeze(env.user).await;
    env.freeze(env.coins[1].into()).await;
    let seize_auth = env.issue_seize_auth(env.coins[1].into()).await;
    env.authority.reconfigure_for_testing().await;
    let error = expect_user_input_error(vote_transaction(
        &env.authority,
        seize_coin_tx(&env, coin, false, &[seize_auth]),
    ));
    assert!(
        matches!(error, UserInputError::IncorrectUserSignature { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_seized_coin_exempts_only_authorizing_addresses() {
    let env = TestEnv::new(true).await;
    let coin = env.coins[0];
    env.execute(env.transfer_tx(coin, env.user, &[])).await;
    env.freeze(env.user).await;
    env.freeze(coin.into()).await;
    let for_coin = env.issue_seize_auth(coin.into()).await;
    env.authority.reconfigure_for_testing().await;

    assert_denied(
        &env,
        seize_coin_tx(&env, coin, false, &[for_coin]),
        env.user,
    );
    let for_user = env.issue_seize_auth(env.user).await;
    vote_transaction(
        &env.authority,
        seize_coin_tx(&env, coin, false, &[for_coin, for_user]),
    )
    .unwrap();
}

/// The issuer names `receiving` as a Receiving input, with `seize_auths` as inputs.
fn receiving_tx(env: &TestEnv, receiving: ObjectID, seize_auths: &[ObjectID]) -> Transaction {
    let mut ptb = ProgrammableTransactionBuilder::new();
    for id in seize_auths {
        ptb.obj(ObjectArg::ImmOrOwnedObject(env.object_ref(id)))
            .unwrap();
    }
    ptb.obj(ObjectArg::Receiving(env.object_ref(&receiving)))
        .unwrap();
    let amount = ptb.pure(0u64).unwrap();
    let split = ptb.command(Command::SplitCoins(Argument::GasCoin, vec![amount]));
    ptb.transfer_arg(env.issuer, split);
    env.issuer_tx(ptb)
}

/// Runs the coin regulation signing check without the input checks that run before it.
fn coin_regulation_check(env: &TestEnv, tx: &Transaction) -> SuiResult {
    let epoch_store = env.authority.epoch_store_for_testing();
    let tx_data = tx.data().transaction_data();
    let (input_objects, receiving_objects) = env.authority.input_loader.read_objects_for_signing(
        None,
        &tx_data.input_objects()?,
        &tx_data.receiving_objects(),
        epoch_store.epoch(),
    )?;
    env.authority.handle_coin_regulation_checks(
        tx_data,
        &CheckedInputObjects::new_for_replay(input_objects),
        &receiving_objects,
        &BTreeMap::new(),
        &epoch_store,
        &mut 0,
    )
}

#[tokio::test]
async fn test_seize_auth_with_receiving_input_rejected() {
    let env = TestEnv::new(true).await;
    env.freeze(env.user).await;
    let seize_auth = env.issue_seize_auth(env.user).await;
    env.authority.reconfigure_for_testing().await;
    assert_eq!(
        expect_user_input_error(vote_transaction(
            &env.authority,
            receiving_tx(&env, env.plain_coin, &[seize_auth]),
        )),
        UserInputError::InvalidWithdrawReservation {
            error: "A transaction with a seize auth may not have Receiving inputs".to_owned(),
        }
    );
    vote_transaction(&env.authority, receiving_tx(&env, env.plain_coin, &[])).unwrap();
}

#[tokio::test]
async fn test_seize_auth_does_not_exempt_receiving_addresses() {
    let env = TestEnv::new(true).await;
    let (owned_by_user, frozen_id) = (env.coins[0], env.coins[1]);
    env.execute(env.transfer_tx(owned_by_user, env.user, &[]))
        .await;
    env.freeze(env.user).await;
    env.freeze(frozen_id.into()).await;
    let for_user = env.issue_seize_auth(env.user).await;
    let for_id = env.issue_seize_auth(frozen_id.into()).await;
    env.authority.reconfigure_for_testing().await;

    for (receiving, seize_auth, frozen) in [
        (owned_by_user, for_user, env.user),
        (frozen_id, for_id, frozen_id.into()),
    ] {
        let tx = receiving_tx(&env, receiving, &[seize_auth]);
        assert_eq!(
            expect_user_input_error(coin_regulation_check(&env, &tx)),
            UserInputError::AddressDeniedForCoin {
                address: frozen,
                coin_type: env.coin_type_name(),
            }
        );
    }
}

#[tokio::test]
async fn test_mutable_freeze_list_input_budget_covers_charge_at_signing() {
    let env = TestEnv::new(true).await;
    let min_budget = env.mutable_freeze_list_min_budget();
    assert_eq!(
        expect_user_input_error(vote_transaction(
            &env.authority,
            env.mutable_freeze_list_tx(min_budget - 1)
        )),
        UserInputError::GasBudgetTooLow {
            gas_budget: min_budget - 1,
            min_budget,
        }
    );
    vote_transaction(&env.authority, env.mutable_freeze_list_tx(min_budget)).unwrap();
}

/// The budget check is signing-only. A certificate whose budget equals the charge still executes:
/// it runs out of gas before the VM runs, pays its whole budget and bumps the FreezeList.
#[tokio::test]
async fn test_mutable_freeze_list_input_budget_below_min_executes_from_certificate() {
    let env = TestEnv::new(true).await;
    let budget = env.mutable_freeze_list_charge();
    let epoch_store = env.authority.epoch_store_for_testing();
    let tx = epoch_store
        .verify_transaction_require_no_aliases(env.mutable_freeze_list_tx(budget))
        .unwrap()
        .into_tx();
    let executable = VerifiedExecutableTransaction::new_from_consensus(tx, epoch_store.epoch());
    let versions = epoch_store
        .assign_shared_object_versions_for_tests(
            env.authority.get_object_cache_reader().as_ref(),
            std::slice::from_ref(&executable),
        )
        .unwrap()
        .into_map()
        .remove(&executable.key())
        .unwrap();

    let (effects, _) = execute_from_consensus(&env.authority, executable, versions).await;
    assert_eq!(
        effects.status().clone().unwrap_err().0,
        ExecutionErrorKind::InsufficientGas
    );
    assert_eq!(effects.gas_cost_summary().computation_cost, budget);
    assert!(
        effects
            .mutated()
            .iter()
            .any(|(oref, _)| oref.0 == SUI_FREEZE_LIST_OBJECT_ID)
    );
}

#[tokio::test]
async fn test_unregulated_coin_unaffected() {
    let env = TestEnv::new(true).await;
    env.freeze(env.issuer).await;
    vote_transaction(
        &env.authority,
        env.transfer_tx(env.plain_coin, env.user, &[]),
    )
    .unwrap();
}

fn freeze_list_field<K, V>(field: FreezeListField<K>, value: V) -> Object
where
    K: Serialize + DeserializeOwned + std::fmt::Debug,
    V: MoveTypeTagTrait + Serialize + DeserializeOwned,
{
    let field = field
        .into_field(value)
        .unwrap()
        .into_move_object_unsafe_for_testing(OBJECT_START_VERSION)
        .unwrap();
    Object::new_move(
        field,
        Owner::ObjectOwner(SUI_FREEZE_LIST_OBJECT_ID.into()),
        TransactionDigest::genesis_marker(),
    )
}

/// A transfer of a `Coin<T>` from a sender that genesis FreezeList state marks frozen for `T`.
async fn frozen_sender_at_genesis(
    enable_coin_regulation: bool,
) -> (Arc<AuthorityState>, Transaction) {
    let (sender, key) = get_account_key_pair();
    let coin_type: TypeTag = "0x1::string::String".parse().unwrap();
    let gas = Object::with_owner_for_testing(sender);
    let coin = Object::new_move(
        MoveObject::new_coin(
            coin_type.clone(),
            OBJECT_START_VERSION,
            ObjectID::random(),
            1,
        ),
        Owner::AddressOwner(sender),
        TransactionDigest::genesis_marker(),
    );
    let coin_type_state = freeze_list_field(
        CoinTypeKey::field(&coin_type),
        CoinTypeState {
            paused: false,
            num_frozen_addresses: 1,
        },
    );
    let frozen_address_state = freeze_list_field(
        FrozenAddressKey::field(&coin_type, sender),
        FrozenAddressState {
            seize_auths: VecSet { contents: vec![] },
            frozen_epoch: 0,
            unfreeze_lock: UnfreezeLock::None,
        },
    );

    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_enable_coin_regulation_for_testing(enable_coin_regulation);
    let authority = TestAuthorityBuilder::new()
        .with_starting_objects(&[
            gas.clone(),
            coin.clone(),
            coin_type_state,
            frozen_address_state,
        ])
        .with_protocol_config(protocol_config)
        .build()
        .await;

    let mut ptb = ProgrammableTransactionBuilder::new();
    ptb.transfer_object(SuiAddress::ZERO, coin.compute_full_object_reference())
        .unwrap();
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let data = TransactionData::new_programmable(
        sender,
        vec![gas.compute_object_reference()],
        ptb.finish(),
        TEST_ONLY_GAS_UNIT_FOR_GENERIC * rgp,
        rgp,
    );
    (
        authority,
        Transaction::from_data_and_signer(data, vec![&key]),
    )
}

async fn vote_with_frozen_sender_at_genesis(enable_coin_regulation: bool) -> Result<(), SuiError> {
    let (authority, tx) = frozen_sender_at_genesis(enable_coin_regulation).await;
    vote_transaction(&authority, tx).map(|_| ())
}

#[tokio::test]
async fn test_coin_regulation_disabled_unaffected() {
    assert!(matches!(
        expect_user_input_error(vote_with_frozen_sender_at_genesis(true).await),
        UserInputError::AddressDeniedForCoin { .. }
    ));
    vote_with_frozen_sender_at_genesis(false).await.unwrap();
}

#[tokio::test]
async fn test_coin_regulation_disabled_execution_ignores_freeze_list() {
    let (authority, tx) = frozen_sender_at_genesis(false).await;
    let (_, effects) = submit_and_execute_with_options(&authority, None, tx)
        .await
        .unwrap();
    let effects = effects.into_data();
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    assert!(
        effects
            .unchanged_consensus_objects()
            .iter()
            .all(|(id, _)| *id != SUI_FREEZE_LIST_OBJECT_ID)
    );
}

/// Votes on `sender`'s transaction with a genesis `SeizeAuth<T>` for `target` as an input, where
/// genesis FreezeList state marks `target` frozen for `T` if `frozen`.
async fn vote_with_genesis_seize_auth(frozen: bool) -> Result<(), SuiError> {
    let (sender, key) = get_account_key_pair();
    let target = SuiAddress::random_for_testing_only();
    let coin_type: TypeTag = "0x1::string::String".parse().unwrap();
    let gas = Object::with_owner_for_testing(sender);
    let contents = bcs::to_bytes(&SeizeAuth {
        id: UID::new(ObjectID::random()),
        frozen_address: target,
        frozen_epoch: 0,
    })
    .unwrap();
    // SAFETY: the contents are a `SeizeAuth` of the given type.
    let seize_auth = unsafe {
        MoveObject::new_from_execution_with_limit(
            MoveObjectType::from(SeizeAuth::type_(coin_type.clone())),
            false,
            OBJECT_START_VERSION,
            contents,
            256,
        )
    }
    .unwrap();
    let seize_auth = Object::new_move(
        seize_auth,
        Owner::AddressOwner(sender),
        TransactionDigest::genesis_marker(),
    );
    let mut starting_objects = vec![gas.clone(), seize_auth.clone()];
    if frozen {
        starting_objects.push(freeze_list_field(
            CoinTypeKey::field(&coin_type),
            CoinTypeState {
                paused: false,
                num_frozen_addresses: 1,
            },
        ));
        starting_objects.push(freeze_list_field(
            FrozenAddressKey::field(&coin_type, target),
            FrozenAddressState {
                seize_auths: VecSet {
                    contents: vec![seize_auth.id()],
                },
                frozen_epoch: 0,
                unfreeze_lock: UnfreezeLock::None,
            },
        ));
    }
    let authority = TestAuthorityBuilder::new()
        .with_starting_objects(&starting_objects)
        .build()
        .await;

    let mut ptb = ProgrammableTransactionBuilder::new();
    ptb.obj(ObjectArg::ImmOrOwnedObject(
        seize_auth.compute_object_reference(),
    ))
    .unwrap();
    let rgp = authority.reference_gas_price_for_testing().unwrap();
    let data = TransactionData::new_programmable(
        sender,
        vec![gas.compute_object_reference()],
        ptb.finish(),
        TEST_ONLY_GAS_UNIT_FOR_GENERIC * rgp,
        rgp,
    );
    let tx = Transaction::from_data_and_signer(data, vec![&key]);
    vote_transaction(&authority, tx).map(|_| ())
}

#[tokio::test]
async fn test_seize_auth_for_frozen_address_passes_vote() {
    vote_with_genesis_seize_auth(true).await.unwrap();
}

#[tokio::test]
#[should_panic(expected = "which is not frozen for")]
async fn test_seize_auth_for_unfrozen_address_is_an_invariant_violation() {
    let _ = vote_with_genesis_seize_auth(false).await;
}

/// An old version of a destroyed SeizeAuth, after its address is unfrozen, is rejected as stale
/// before the SeizeAuth check sees it.
#[tokio::test]
async fn test_stale_seize_auth_after_unfreeze_is_rejected() {
    let env = TestEnv::new(true).await;
    env.freeze(env.user).await;
    let seize_auth = env.issue_seize_auth(env.user).await;
    let stale = env.object_ref(&seize_auth);

    let mut ptb = ProgrammableTransactionBuilder::new();
    let freeze_list = ptb
        .obj(env.system_object_arg(SUI_FREEZE_LIST_OBJECT_ID))
        .unwrap();
    let auth = ptb.obj(ObjectArg::ImmOrOwnedObject(stale)).unwrap();
    ptb.programmable_move_call(
        SUI_FRAMEWORK_PACKAGE_ID,
        ident_str!("coin_regulation").to_owned(),
        ident_str!("destroy_seize_auth").to_owned(),
        vec![env.coin_type()],
        vec![freeze_list, auth],
    );
    env.execute(env.issuer_tx(ptb)).await;
    env.authority.reconfigure_for_testing().await;
    let mut ptb = ProgrammableTransactionBuilder::new();
    let user = ptb.pure(env.user).unwrap();
    env.regulation_call(&mut ptb, "unfreeze_address", vec![user]);
    env.execute(env.issuer_tx(ptb)).await;

    let mut ptb = ProgrammableTransactionBuilder::new();
    ptb.obj(ObjectArg::ImmOrOwnedObject(stale)).unwrap();
    let error = expect_user_input_error(vote_transaction(&env.authority, env.issuer_tx(ptb)));
    assert!(
        matches!(
            error,
            UserInputError::ObjectNotFound { .. }
                | UserInputError::ObjectDeleted { .. }
                | UserInputError::ObjectVersionUnavailableForConsumption { .. }
        ),
        "{error:?}"
    );
}
