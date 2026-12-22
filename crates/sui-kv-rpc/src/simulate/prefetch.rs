// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The reads of a simulation that its request names, which [`prefetch`] makes before the
//! simulation runs, so that its blocking thread finds them in the request's caches instead of
//! waiting on BigTable for each in turn.
//!
//! The first round reads what the request names:
//!
//! - The request's inputs, gas payment, and receiving objects.
//! - The packages that its commands call, name in a type, publish against, or upgrade.
//! - The accumulator fields that its withdrawals and coin reservations draw on, and the gas
//!   owner's SUI balance when no coin pays for gas.
//! - The system objects that every transaction reads, and the Move standard library and the Sui
//!   framework, which every execution loads.
//!
//! The second round reads what the first round's objects name: the packages in each user
//! package's linkage table, the packages of each object's type, and the system state's inner
//! object, if the request names the system state.
//!
//! The Sui system package (`0x3`) is not among what every request names. The VM of an epoch
//! loads it once, on its first simulation, and naming it would cost each request a read of its
//! version. A request names it when it calls into it, or names an object of one of its types,
//! such as the system state.
//!
//! A request that names its inputs by ID alone, to be resolved, names the same objects but not
//! their versions. Reads that depend on what the transaction does, such as a dynamic field, are
//! not named, and the simulation blocks on them.
//!
//! A request that has more commands than its protocol allows, or more inputs, names only what
//! every request names, because the core refuses it before it reads any of its objects. The core
//! counts every input of a request that it resolves. Of a transaction given whole, it counts the
//! object inputs, the receiving objects, and the packages that the commands name. Each round
//! reads at most [`MAX_ROUND_READS`] objects for the same reason.

use std::collections::BTreeSet;
use std::str::FromStr;

use move_core_types::language_storage::StructTag;
use sui_protocol_config::ProtocolConfig;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::Transaction as ProtoTransaction;
use sui_rpc::proto::sui::rpc::v2::command;
use sui_rpc::proto::sui::rpc::v2::funds_withdrawal;
use sui_rpc::proto::sui::rpc::v2::transaction_kind;
use sui_types::IMPLICITLY_READ_SYSTEM_OBJECTS;
use sui_types::MOVE_STDLIB_PACKAGE_ID;
use sui_types::SUI_FRAMEWORK_PACKAGE_ID;
use sui_types::SUI_SYSTEM_STATE_OBJECT_ID;
use sui_types::TypeTag;
use sui_types::accumulator_root::AccumulatorValue;
use sui_types::balance::Balance;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SuiAddress;
use sui_types::coin_reservation::ParsedDigest;
use sui_types::coin_reservation::ParsedObjectRefWithdrawal;
use sui_types::digests::ChainIdentifier;
use sui_types::gas_coin::GAS;
use sui_types::object::Data;
use sui_types::object::Object;
use sui_types::parse_sui_type_tag;
use sui_types::sui_system_state::SuiSystemStateWrapper;
use sui_types::sui_system_state::sui_system_state_inner_id;
use sui_types::transaction::InputObjectKind;
use sui_types::transaction::TransactionData;
use sui_types::transaction::TransactionDataAPI;
use sui_types::transaction::TransactionKind;
use tokio::time::Instant;

use super::snapshot::SnapshotStore;

/// The most objects that one round of [`prefetch`] reads. A transaction may have at most
/// `max_input_objects` inputs, and its commands name few packages beyond the ones its inputs
/// and types name, so a round that names more belongs to a request that the core refuses.
pub(super) const MAX_ROUND_READS: usize = 4096;

/// Read into `store`'s caches what a simulation of `request` reads and the request names, in two
/// rounds (see the module documentation), every read ending by `until`. `chain` decodes the
/// request's coin reservations, and `protocol_config` limits the transaction's size.
pub(super) async fn prefetch(
    store: &SnapshotStore,
    request: &SimulateTransactionRequest,
    chain: ChainIdentifier,
    protocol_config: &ProtocolConfig,
    until: Instant,
) {
    let named = named_reads(request, chain, protocol_config);
    let found = store.prefetch(named.iter().copied(), until).await;
    let next: BTreeSet<ObjectID> = found
        .iter()
        .flat_map(next_reads)
        .filter(|id| !named.contains(id))
        .collect();
    if !next.is_empty() && next.len() <= MAX_ROUND_READS {
        store.prefetch(next, until).await;
    }
}

/// The objects and packages that a simulation of `request` reads, as far as the request names
/// them: the first round of [`prefetch`].
pub(super) fn named_reads(
    request: &SimulateTransactionRequest,
    chain: ChainIdentifier,
    protocol_config: &ProtocolConfig,
) -> BTreeSet<ObjectID> {
    let always: BTreeSet<ObjectID> = IMPLICITLY_READ_SYSTEM_OBJECTS
        .iter()
        .copied()
        .chain([MOVE_STDLIB_PACKAGE_ID, SUI_FRAMEWORK_PACKAGE_ID])
        .collect();
    let Some(proto) = request.transaction.as_ref() else {
        return always;
    };
    let mut reads = always.clone();
    // The core parses the transaction the same way. It refuses a request whose BCS or
    // transaction data does not parse, and resolves one without BCS that is not complete.
    match sui_sdk_types::Transaction::try_from(proto) {
        Ok(transaction) => {
            if let Ok(transaction) = TransactionData::try_from(transaction) {
                transaction_reads(&transaction, chain, protocol_config, &mut reads);
            }
        }
        Err(_) if proto.bcs.is_some() => {}
        Err(_) => unresolved_reads(proto, protocol_config, &mut reads),
    }
    if reads.len() > MAX_ROUND_READS {
        return always;
    }
    reads
}

/// The objects that a simulation reads because it read `object`: the second round of
/// [`prefetch`].
pub(super) fn next_reads(object: &Object) -> BTreeSet<ObjectID> {
    let mut reads = BTreeSet::new();
    match &object.data {
        Data::Package(package) => {
            reads.extend(
                package
                    .linkage_table()
                    .values()
                    .map(|upgrade| upgrade.upgraded_id),
            );
        }
        Data::Move(move_object) => {
            struct_packages(&StructTag::from(move_object.type_().clone()), &mut reads);
            if object.id() == SUI_SYSTEM_STATE_OBJECT_ID
                && let Ok(wrapper) =
                    bcs::from_bytes::<SuiSystemStateWrapper>(move_object.contents())
            {
                reads.insert(sui_system_state_inner_id(wrapper.version));
            }
        }
    }
    reads
}

/// Add to `reads` what `transaction`, which names every input by its full reference, names, if
/// it is a programmable transaction within `protocol_config`'s limits.
fn transaction_reads(
    transaction: &TransactionData,
    chain: ChainIdentifier,
    protocol_config: &ProtocolConfig,
    reads: &mut BTreeSet<ObjectID>,
) {
    let TransactionKind::ProgrammableTransaction(programmable) = transaction.kind() else {
        return;
    };
    // `ProgrammableTransaction::validity_check`, which the core runs before it reads any object,
    // counts these inputs, which include the packages that the commands name.
    let Ok(object_inputs) = programmable.input_objects() else {
        return;
    };
    if !within_limits(
        object_inputs.len() + transaction.receiving_objects().len(),
        programmable.commands.len(),
        protocol_config,
    ) {
        return;
    }
    // A transaction with a duplicate input fails the input checks before it reads anything else.
    if let Ok(inputs) = transaction.input_objects() {
        reads.extend(inputs.iter().map(InputObjectKind::object_id));
    }
    reads.extend(transaction.receiving_objects().iter().map(|(id, _, _)| *id));

    let gas_reservations = transaction
        .gas()
        .iter()
        .copied()
        .filter(|(_, _, digest)| ParsedDigest::is_coin_reservation_digest(digest));
    for reservation in transaction
        .kind()
        .get_coin_reservation_obj_refs()
        .chain(gas_reservations)
    {
        if let Some(parsed) = ParsedObjectRefWithdrawal::parse(&reservation, chain) {
            reads.insert(parsed.unmasked_object_id);
        }
    }
    for withdrawal in transaction.kind().get_funds_withdrawals() {
        reads.extend(balance_field(
            withdrawal.owner_for_withdrawal(transaction),
            &withdrawal.type_arg.to_type_tag(),
        ));
    }
    if transaction.gas().is_empty() {
        reads.extend(sui_balance_field(transaction.gas_owner()));
    }
}

/// Add to `reads` what `transaction`, which the core resolves before it simulates, names, if it is
/// within `protocol_config`'s limits. A value that does not parse names nothing, and the core
/// refuses it.
fn unresolved_reads(
    transaction: &ProtoTransaction,
    protocol_config: &ProtocolConfig,
    reads: &mut BTreeSet<ObjectID>,
) {
    let Some(transaction_kind::Data::ProgrammableTransaction(programmable)) = transaction
        .kind
        .as_ref()
        .and_then(|kind| kind.data.as_ref())
    else {
        return;
    };
    if !within_limits(
        programmable.inputs.len(),
        programmable.commands.len(),
        protocol_config,
    ) {
        return;
    }

    let payment = transaction.gas_payment.as_ref();
    let payment_objects = payment
        .map(|payment| payment.objects.as_slice())
        .unwrap_or_default();
    reads.extend(
        payment_objects
            .iter()
            .filter_map(|object| object_id(object.object_id.as_deref()?)),
    );
    let sender = transaction
        .sender
        .as_deref()
        .and_then(|sender| SuiAddress::from_str(sender).ok());
    let gas_owner = match payment.and_then(|payment| payment.owner.as_deref()) {
        Some(owner) => SuiAddress::from_str(owner).ok(),
        None => sender,
    };
    if payment_objects.is_empty()
        && let Some(gas_owner) = gas_owner
    {
        reads.extend(sui_balance_field(gas_owner));
    }

    for input in &programmable.inputs {
        reads.extend(input.object_id.as_deref().and_then(object_id));
        if let Some(withdrawal) = &input.funds_withdrawal {
            let owner = match withdrawal.source() {
                funds_withdrawal::Source::Sender => sender,
                funds_withdrawal::Source::Sponsor => gas_owner,
                funds_withdrawal::Source::SenderAllowance => withdrawal
                    .funder
                    .as_deref()
                    .and_then(|funder| SuiAddress::from_str(funder).ok()),
                funds_withdrawal::Source::FrozenAddress => withdrawal
                    .seized_from
                    .as_deref()
                    .and_then(|seized_from| SuiAddress::from_str(seized_from).ok()),
                // The core withdraws from the sender when a withdrawal does not say where from.
                _ => sender,
            };
            let coin_type = withdrawal
                .coin_type
                .as_deref()
                .and_then(|coin_type| parse_sui_type_tag(coin_type).ok());
            if let (Some(owner), Some(coin_type)) = (owner, coin_type) {
                reads.extend(balance_field(owner, &Balance::type_tag(coin_type)));
            }
        }
    }
    for command in &programmable.commands {
        match &command.command {
            Some(command::Command::MoveCall(call)) => {
                reads.extend(call.package.as_deref().and_then(object_id));
                for type_argument in &call.type_arguments {
                    type_packages(type_argument, reads);
                }
            }
            Some(command::Command::MakeMoveVector(make)) => {
                if let Some(element_type) = &make.element_type {
                    type_packages(element_type, reads);
                }
            }
            Some(command::Command::Publish(publish)) => {
                reads.extend(publish.dependencies.iter().filter_map(|id| object_id(id)));
            }
            Some(command::Command::Upgrade(upgrade)) => {
                reads.extend(upgrade.package.as_deref().and_then(object_id));
                reads.extend(upgrade.dependencies.iter().filter_map(|id| object_id(id)));
            }
            _ => {}
        }
    }
}

/// Whether a programmable transaction with `inputs` inputs, as the core counts them (see the
/// module documentation), and `commands` commands is within `protocol_config`'s limits, which the
/// core checks before it reads the transaction's objects.
fn within_limits(inputs: usize, commands: usize, protocol_config: &ProtocolConfig) -> bool {
    commands < protocol_config.max_programmable_tx_commands() as usize
        && inputs <= protocol_config.max_input_objects() as usize
}

fn object_id(id: &str) -> Option<ObjectID> {
    ObjectID::from_str(id).ok()
}

/// Add to `reads` the packages that the type `type_tag`, as a request spells it, names.
fn type_packages(type_tag: &str, reads: &mut BTreeSet<ObjectID>) {
    if let Ok(type_tag) = parse_sui_type_tag(type_tag) {
        type_tag_packages(&type_tag, reads);
    }
}

/// Add to `reads` the packages that `type_tag` names.
fn type_tag_packages(type_tag: &TypeTag, reads: &mut BTreeSet<ObjectID>) {
    // A loop rather than recursion: a request chooses how deeply its types nest.
    let mut pending = vec![type_tag];
    while let Some(type_tag) = pending.pop() {
        match type_tag {
            TypeTag::Struct(struct_tag) => {
                reads.insert(struct_tag.address.into());
                pending.extend(&struct_tag.type_params);
            }
            TypeTag::Vector(element) => pending.push(element),
            _ => {}
        }
    }
}

/// Add to `reads` the packages that `struct_tag` names.
fn struct_packages(struct_tag: &StructTag, reads: &mut BTreeSet<ObjectID>) {
    reads.insert(struct_tag.address.into());
    for type_param in &struct_tag.type_params {
        type_tag_packages(type_param, reads);
    }
}

/// The accumulator field of `owner`'s balance of type `balance_type`, a `Balance<T>`.
fn balance_field(owner: SuiAddress, balance_type: &TypeTag) -> Option<ObjectID> {
    AccumulatorValue::get_field_id(owner, balance_type)
        .ok()
        .map(|id| *id.inner())
}

/// The accumulator field of `owner`'s SUI balance.
fn sui_balance_field(owner: SuiAddress) -> Option<ObjectID> {
    balance_field(owner, &Balance::type_tag(GAS::type_tag()))
}
