// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

module sui::tx_context;

use sui::scratch;

/// Allows calling `sui::scratch::add` as `.scratch_add(permit, key, value)`.
public use fun scratch::add as TxContext.scratch_add;

/// Allows calling `sui::scratch::read` as `.scratch_read(permit, key)`.
public use fun scratch::read as TxContext.scratch_read;

/// Allows calling `sui::scratch::remove` as `.scratch_remove(permit, key)`.
public use fun scratch::remove as TxContext.scratch_remove;

/// Allows calling `sui::scratch::exists` as `.scratch_exists(permit, key)`.
public use fun scratch::exists as TxContext.scratch_exists;

/// Allows calling `sui::scratch::exists_with_type` as `.scratch_exists_with_type(permit, key)`.
public use fun scratch::exists_with_type as TxContext.scratch_exists_with_type;

/// Allows calling `sui::scratch::read_opt` as `.scratch_read_opt(permit, key)`.
public use fun scratch::read_opt as TxContext.scratch_read_opt;

/// Allows calling `sui::scratch::remove_opt` as `.scratch_remove_opt(permit, key)`.
public use fun scratch::remove_opt as TxContext.scratch_remove_opt;

/// Allows calling `sui::scratch::replace` as `.scratch_replace(permit, key, value)`.
public use fun scratch::replace as TxContext.scratch_replace;

/// Allows calling `sui::scratch::get_do` as `.scratch_get_do!(permit, key, f)`.
public use fun scratch::get_do as TxContext.scratch_get_do;

/// Allows calling `sui::scratch::get_mut_do` as `.scratch_get_mut_do!(permit, key, f)`.
public use fun scratch::get_mut_do as TxContext.scratch_get_mut_do;

/// Allows calling `sui::scratch::get_fold` as `.scratch_get_fold!(permit, key, none, some)`.
public use fun scratch::get_fold as TxContext.scratch_get_fold;

/// Allows calling `sui::scratch::get_mut_fold` as `.scratch_get_mut_fold!(permit, key, none, some)`.
public use fun scratch::get_mut_fold as TxContext.scratch_get_mut_fold;

/// Allows calling `sui::scratch::internal_add` as `.scratch_internal_add!(key, value)`.
public use fun scratch::internal_add as TxContext.scratch_internal_add;

/// Allows calling `sui::scratch::internal_read` as `.scratch_internal_read!(key)`.
public use fun scratch::internal_read as TxContext.scratch_internal_read;

/// Allows calling `sui::scratch::internal_remove` as `.scratch_internal_remove!(key)`.
public use fun scratch::internal_remove as TxContext.scratch_internal_remove;

/// Allows calling `sui::scratch::internal_exists` as `.scratch_internal_exists!(key)`.
public use fun scratch::internal_exists as TxContext.scratch_internal_exists;

/// Allows calling `sui::scratch::internal_exists_with_type` as
/// `.scratch_internal_exists_with_type!(key)`.
public use fun scratch::internal_exists_with_type as TxContext.scratch_internal_exists_with_type;

/// Allows calling `sui::scratch::internal_read_opt` as `.scratch_internal_read_opt!(key)`.
public use fun scratch::internal_read_opt as TxContext.scratch_internal_read_opt;

/// Allows calling `sui::scratch::internal_remove_opt` as `.scratch_internal_remove_opt!(key)`.
public use fun scratch::internal_remove_opt as TxContext.scratch_internal_remove_opt;

/// Allows calling `sui::scratch::internal_replace` as `.scratch_internal_replace!(key, value)`.
public use fun scratch::internal_replace as TxContext.scratch_internal_replace;

/// Allows calling `sui::scratch::internal_get_do` as `.scratch_internal_get_do!(key, f)`.
public use fun scratch::internal_get_do as TxContext.scratch_internal_get_do;

/// Allows calling `sui::scratch::internal_get_mut_do` as `.scratch_internal_get_mut_do!(key, f)`.
public use fun scratch::internal_get_mut_do as TxContext.scratch_internal_get_mut_do;

/// Allows calling `sui::scratch::internal_get_fold` as
/// `.scratch_internal_get_fold!(key, none, some)`.
public use fun scratch::internal_get_fold as TxContext.scratch_internal_get_fold;

/// Allows calling `sui::scratch::internal_get_mut_fold` as
/// `.scratch_internal_get_mut_fold!(key, none, some)`.
public use fun scratch::internal_get_mut_fold as TxContext.scratch_internal_get_mut_fold;

#[test_only]
/// Number of bytes in an tx hash (which will be the transaction digest)
const TX_HASH_LENGTH: u64 = 32;

#[test_only]
/// Expected an tx hash of length 32, but found a different length
const EBadTxHashLength: u64 = 0;

#[test_only, allow(unused_const)]
/// No object IDs have been created. Raised by the native function `last_created_id`.
const ENoIDsCreated: u64 = 1;

#[test_only, error(code = 100)]
const EDuplicateTxHash: vector<u8> =
    b"A `TxContext` was already created with this `tx_hash` in this test, which would create duplicate object IDs. Use `tx_context::dummy` or `tx_context::new_from_hint`, or get a `tx_hash` from `tx_context::unique_tx_hash` or `tx_context::unique_tx_hash_with_hint`";

#[allow(unused_field)]
/// Information about the transaction currently being executed.
/// This cannot be constructed by a transaction--it is a privileged object created by
/// the VM and passed in to the entrypoint of the transaction as `&mut TxContext`.
public struct TxContext has drop {
    /// The address of the user that signed the current transaction
    sender: address,
    /// Hash of the current transaction
    tx_hash: vector<u8>,
    /// The current epoch number
    epoch: u64,
    /// Timestamp that the epoch started at
    epoch_timestamp_ms: u64,
    /// Counter recording the number of fresh id's created while executing
    /// this transaction. Always 0 at the start of a transaction
    ids_created: u64,
}

/// Return the address of the user that signed the current
/// transaction
public fun sender(_self: &TxContext): address {
    native_sender()
}
native fun native_sender(): address;

/// Return the transaction digest (hash of transaction inputs).
/// Please do not use as a source of randomness.
public fun digest(_self: &TxContext): &vector<u8> {
    native_digest()
}
native fun native_digest(): &vector<u8>;

/// Return the current epoch
public fun epoch(_self: &TxContext): u64 {
    native_epoch()
}
native fun native_epoch(): u64;

/// Return the epoch start time as a unix timestamp in milliseconds.
public fun epoch_timestamp_ms(_self: &TxContext): u64 {
    native_epoch_timestamp_ms()
}
native fun native_epoch_timestamp_ms(): u64;

/// Return the adress of the transaction sponsor or `None` if there was no sponsor.
public fun sponsor(_self: &TxContext): Option<address> {
    option_sponsor()
}

/// Create an `address` that has not been used. As it is an object address, it will never
/// occur as the address for a user.
/// In other words, the generated address is a globally unique object ID.
public fun fresh_object_address(_ctx: &mut TxContext): address {
    fresh_id()
}
native fun fresh_id(): address;

/// Return the reference gas price in effect for the epoch the transaction
/// is being executed in.
public fun reference_gas_price(_self: &TxContext): u64 {
    native_rgp()
}
native fun native_rgp(): u64;

/// Return the gas price submitted for the current transaction.
/// That is the value the user submitted with the transaction data.
public fun gas_price(_self: &TxContext): u64 {
    native_gas_price()
}
native fun native_gas_price(): u64;

// ==== test-only functions ====
#[test_only]
/// Return the number of id's created by the current transaction.
public fun ids_created(_self: &TxContext): u64 {
    native_ids_created()
}
#[allow(unused_function)]
native fun native_ids_created(): u64;

#[test_only]
/// Return the gas budget for the current transaction.
public fun gas_budget(_self: &TxContext): u64 {
    native_gas_budget()
}
#[allow(unused_function)]
// native function to retrieve gas budget, currently not exposed
native fun native_gas_budget(): u64;

#[test_only]
/// Create a `TxContext` for testing. All fields can be provided.
/// Aborts with `EDuplicateTxHash` if `tx_hash` was already used for a `TxContext` in this test.
public fun create(
    sender: address,
    tx_hash: vector<u8>,
    epoch: u64,
    epoch_timestamp_ms: u64,
    ids_created: u64,
    rgp: u64,
    gas_price: u64,
    gas_budget: u64,
    sponsor: Option<address>,
): TxContext {
    assert!(tx_hash.length() == TX_HASH_LENGTH, EBadTxHashLength);
    assert!(register_tx_hash(tx_hash), EDuplicateTxHash);
    replace(
        sender,
        tx_hash,
        epoch,
        epoch_timestamp_ms,
        ids_created,
        rgp,
        gas_price,
        gas_budget,
        sponsor.to_vec(),
    );
    TxContext {
        sender: @0x0,
        tx_hash: vector[],
        epoch: 0,
        epoch_timestamp_ms: 0,
        ids_created: 0,
    }
}

#[test_only]
/// Create a `TxContext` for testing
/// Aborts with `EDuplicateTxHash` if `tx_hash` was already used for a `TxContext` in this test.
public fun new(
    sender: address,
    tx_hash: vector<u8>,
    epoch: u64,
    epoch_timestamp_ms: u64,
    ids_created: u64,
): TxContext {
    assert!(tx_hash.length() == TX_HASH_LENGTH, EBadTxHashLength);
    create(
        sender,
        tx_hash,
        epoch,
        epoch_timestamp_ms,
        ids_created,
        native_rgp(),
        native_gas_price(),
        native_gas_budget(),
        option_sponsor(),
    )
}

#[test_only]
/// Create a `TxContext` for testing, with a potentially non-zero epoch number.
/// The digest is `dummy_tx_hash_with_hint(hint)` the first time `hint` is used in a test, and a
/// new unique digest after that.
public fun new_from_hint(
    addr: address,
    hint: u64,
    epoch: u64,
    epoch_timestamp_ms: u64,
    ids_created: u64,
): TxContext {
    new(addr, unique_tx_hash_with_hint(hint), epoch, epoch_timestamp_ms, ids_created)
}

#[test_only]
/// Create a dummy `TxContext` for testing. Each call in a test uses a different digest.
public fun dummy(): TxContext {
    let tx_hash = x"3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532";
    new(@0x0, unique_tx_hash(tx_hash), 0, 0, 0)
}

#[test_only]
/// Utility for creating input hashes. The same `hint` always gives the same hash, so using a
/// `hint` twice in a test with `new` or `create` aborts with `EDuplicateTxHash`.
public fun dummy_tx_hash_with_hint(hint: u64): vector<u8> {
    // The BCS bytes of a `u256` have length `TX_HASH_LENGTH`
    std::bcs::to_bytes(&(hint as u256))
}

#[test_only]
/// Utility for creating unique input hashes for `new` and `create`. Each call in a test returns a
/// different hash, which is `dummy_tx_hash_with_hint(hint)` if it is available.
public fun unique_tx_hash_with_hint(hint: u64): vector<u8> {
    unique_tx_hash(dummy_tx_hash_with_hint(hint))
}

#[test_only]
public fun get_ids_created(self: &TxContext): u64 {
    ids_created(self)
}

#[test_only]
/// Return the most recent created object ID.
public fun last_created_object_id(_self: &TxContext): address {
    last_created_id()
}
#[test_only]
native fun last_created_id(): address;

#[test_only]
public fun increment_epoch_number(self: &mut TxContext) {
    let epoch = self.epoch() + 1;
    replace(
        native_sender(),
        *self.digest(),
        epoch,
        native_epoch_timestamp_ms(),
        native_ids_created(),
        native_rgp(),
        native_gas_price(),
        native_gas_budget(),
        native_sponsor(),
    );
}

#[test_only]
public fun increment_epoch_timestamp(self: &mut TxContext, delta_ms: u64) {
    let epoch_timestamp_ms = self.epoch_timestamp_ms() + delta_ms;
    replace(
        native_sender(),
        *self.digest(),
        native_epoch(),
        epoch_timestamp_ms,
        native_ids_created(),
        native_rgp(),
        native_gas_price(),
        native_gas_budget(),
        native_sponsor(),
    );
}

fun option_sponsor(): Option<address> {
    let sponsor = native_sponsor();
    if (sponsor.length() == 0) option::none() else option::some(sponsor[0])
}
native fun native_sponsor(): vector<address>;

#[test_only]
native fun replace(
    sender: address,
    tx_hash: vector<u8>,
    epoch: u64,
    epoch_timestamp_ms: u64,
    ids_created: u64,
    rgp: u64,
    gas_price: u64,
    gas_budget: u64,
    sponsor: vector<address>,
);

#[test_only]
/// Record `tx_hash` as used in this test. Returns false if it was already used.
native fun register_tx_hash(tx_hash: vector<u8>): bool;

#[test_only]
/// Return `tx_hash` if it is not registered and was not returned by an earlier call, and a new
/// unique hash otherwise. Does not register the result, so that `create` can.
public native fun unique_tx_hash(tx_hash: vector<u8>): vector<u8>;

#[allow(unused_function)]
/// Native function for deriving an ID via hash(tx_hash || ids_created)
native fun derive_id(tx_hash: vector<u8>, ids_created: u64): address;
