// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Seizing a coin type with a type argument from an upgraded package.
// The freeze and the SeizeAuth name the type as V2::m::One<V3::m::New>.
// Named by its defining IDs it is V1::m::One<V2::m::New>.

//# init --accounts A B C --addresses V1=0x0 V2=0x0 V3=0x0 --enable-feature-flags create_freeze_list --enable-feature-flags enable_coin_regulation

//# publish --upgradeable --sender A
#[allow(unused)]
module V1::m {
    use std::ascii::String;
    use std::type_name;
    use sui::balance::Balance;
    use sui::coin::{Coin, TreasuryCap};
    use sui::coin_registry::{Self, CoinRegistry, CurrencyInitializer};
    use sui::dynamic_field as df;

    public struct Old has key { id: UID }
    public struct One<phantom A> has key { id: UID }

    public struct Wrapper<phantom T> has key {
        id: UID,
        coin: Coin<T>,
    }

    public struct Name has key {
        id: UID,
        name: String,
    }

    // Holds a `Balance<T>` in the dynamic field `0u64`, so the coin type is not in its own type.
    public struct Box has key { id: UID }

    public fun create_old(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (currency, treasury_cap) = coin_registry::new_currency<Old>(
            registry,
            9,
            b"UP".to_string(),
            b"Upgrade".to_string(),
            b"".to_string(),
            b"".to_string(),
            ctx,
        );
        finish(currency, treasury_cap, b, ctx);
    }

    public fun create_one<A>(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (currency, treasury_cap) = coin_registry::new_currency<One<A>>(
            registry,
            9,
            b"UP".to_string(),
            b"Upgrade".to_string(),
            b"".to_string(),
            b"".to_string(),
            ctx,
        );
        finish(currency, treasury_cap, b, ctx);
    }

    // Fresh IDs in order: TreasuryCap, ComplianceCap, MetadataCap, A's Coin, B's Coin, B's Wrapper,
    // A's Wrapper, Name, B's Box, A's Box.
    fun finish<T>(
        mut currency: CurrencyInitializer<T>,
        mut treasury_cap: TreasuryCap<T>,
        b: address,
        ctx: &mut TxContext,
    ) {
        let cap = currency.make_compliance_regulated(true, ctx);
        let metadata_cap = currency.finalize(ctx);
        let mut coin = treasury_cap.mint(10000, ctx);
        transfer::public_transfer(coin.split(100, ctx), b);
        coin.split(100, ctx).send_funds(b);
        transfer::transfer(Wrapper { id: object::new(ctx), coin: coin.split(10, ctx) }, b);
        transfer::transfer(
            Wrapper { id: object::new(ctx), coin: coin.split(10, ctx) },
            ctx.sender(),
        );
        transfer::transfer(
            Name { id: object::new(ctx), name: type_name::with_defining_ids<T>().into_string() },
            ctx.sender(),
        );
        let mut box = Box { id: object::new(ctx) };
        df::add(&mut box.id, 0u64, coin.split(10, ctx).into_balance());
        transfer::transfer(box, b);
        let mut box = Box { id: object::new(ctx) };
        df::add(&mut box.id, 0u64, coin.split(10, ctx).into_balance());
        transfer::transfer(box, ctx.sender());
        transfer::public_transfer(coin, ctx.sender());
        transfer::public_transfer(cap, ctx.sender());
        transfer::public_transfer(metadata_cap, ctx.sender());
        transfer::public_freeze_object(treasury_cap);
    }

    public fun split_wrapped<T>(
        wrapper: &mut Wrapper<T>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext,
    ) {
        transfer::public_transfer(wrapper.coin.split(amount, ctx), recipient);
    }

    public fun send_wrapped_funds<T>(
        wrapper: &mut Wrapper<T>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext,
    ) {
        wrapper.coin.split(amount, ctx).send_funds(recipient);
    }

    public fun give_wrapped<T>(wrapper: Wrapper<T>, recipient: address) {
        transfer::transfer(wrapper, recipient);
    }

    public fun peek_boxed<T>(box: &Box): u64 {
        df::borrow<u64, Balance<T>>(&box.id, 0).value()
    }

    public fun rebox<T>(box: &mut Box) {
        let balance: Balance<T> = df::remove(&mut box.id, 0u64);
        df::add(&mut box.id, 1u64, balance);
    }
}

//# upgrade --package V1 --upgrade-capability 1,1 --sender A
#[allow(unused)]
module V2::m {
    use std::ascii::String;
    use std::type_name;
    use sui::balance::Balance;
    use sui::coin::{Coin, TreasuryCap};
    use sui::coin_registry::{Self, CoinRegistry, CurrencyInitializer};
    use sui::dynamic_field as df;

    public struct Old has key { id: UID }
    public struct One<phantom A> has key { id: UID }

    public struct Wrapper<phantom T> has key {
        id: UID,
        coin: Coin<T>,
    }

    public struct Name has key {
        id: UID,
        name: String,
    }

    // Holds a `Balance<T>` in the dynamic field `0u64`, so the coin type is not in its own type.
    public struct Box has key { id: UID }

    public fun create_old(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (currency, treasury_cap) = coin_registry::new_currency<Old>(
            registry,
            9,
            b"UP".to_string(),
            b"Upgrade".to_string(),
            b"".to_string(),
            b"".to_string(),
            ctx,
        );
        finish(currency, treasury_cap, b, ctx);
    }

    public fun create_one<A>(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (currency, treasury_cap) = coin_registry::new_currency<One<A>>(
            registry,
            9,
            b"UP".to_string(),
            b"Upgrade".to_string(),
            b"".to_string(),
            b"".to_string(),
            ctx,
        );
        finish(currency, treasury_cap, b, ctx);
    }

    // Fresh IDs in order: TreasuryCap, ComplianceCap, MetadataCap, A's Coin, B's Coin, B's Wrapper,
    // A's Wrapper, Name, B's Box, A's Box.
    fun finish<T>(
        mut currency: CurrencyInitializer<T>,
        mut treasury_cap: TreasuryCap<T>,
        b: address,
        ctx: &mut TxContext,
    ) {
        let cap = currency.make_compliance_regulated(true, ctx);
        let metadata_cap = currency.finalize(ctx);
        let mut coin = treasury_cap.mint(10000, ctx);
        transfer::public_transfer(coin.split(100, ctx), b);
        coin.split(100, ctx).send_funds(b);
        transfer::transfer(Wrapper { id: object::new(ctx), coin: coin.split(10, ctx) }, b);
        transfer::transfer(
            Wrapper { id: object::new(ctx), coin: coin.split(10, ctx) },
            ctx.sender(),
        );
        transfer::transfer(
            Name { id: object::new(ctx), name: type_name::with_defining_ids<T>().into_string() },
            ctx.sender(),
        );
        let mut box = Box { id: object::new(ctx) };
        df::add(&mut box.id, 0u64, coin.split(10, ctx).into_balance());
        transfer::transfer(box, b);
        let mut box = Box { id: object::new(ctx) };
        df::add(&mut box.id, 0u64, coin.split(10, ctx).into_balance());
        transfer::transfer(box, ctx.sender());
        transfer::public_transfer(coin, ctx.sender());
        transfer::public_transfer(cap, ctx.sender());
        transfer::public_transfer(metadata_cap, ctx.sender());
        transfer::public_freeze_object(treasury_cap);
    }

    public fun split_wrapped<T>(
        wrapper: &mut Wrapper<T>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext,
    ) {
        transfer::public_transfer(wrapper.coin.split(amount, ctx), recipient);
    }

    public fun send_wrapped_funds<T>(
        wrapper: &mut Wrapper<T>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext,
    ) {
        wrapper.coin.split(amount, ctx).send_funds(recipient);
    }

    public fun give_wrapped<T>(wrapper: Wrapper<T>, recipient: address) {
        transfer::transfer(wrapper, recipient);
    }

    public fun peek_boxed<T>(box: &Box): u64 {
        df::borrow<u64, Balance<T>>(&box.id, 0).value()
    }

    public fun rebox<T>(box: &mut Box) {
        let balance: Balance<T> = df::remove(&mut box.id, 0u64);
        df::add(&mut box.id, 1u64, balance);
    }

    // First defined in version 2.
    public struct New has key { id: UID }

    public fun create_new(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (currency, treasury_cap) = coin_registry::new_currency<New>(
            registry,
            9,
            b"UP".to_string(),
            b"Upgrade".to_string(),
            b"".to_string(),
            b"".to_string(),
            ctx,
        );
        finish(currency, treasury_cap, b, ctx);
    }
}

//# upgrade --package V2 --upgrade-capability 1,1 --sender A
#[allow(unused)]
module V3::m {
    use std::ascii::String;
    use std::type_name;
    use sui::balance::Balance;
    use sui::coin::{Coin, TreasuryCap};
    use sui::coin_registry::{Self, CoinRegistry, CurrencyInitializer};
    use sui::dynamic_field as df;

    public struct Old has key { id: UID }
    public struct One<phantom A> has key { id: UID }

    public struct Wrapper<phantom T> has key {
        id: UID,
        coin: Coin<T>,
    }

    public struct Name has key {
        id: UID,
        name: String,
    }

    // Holds a `Balance<T>` in the dynamic field `0u64`, so the coin type is not in its own type.
    public struct Box has key { id: UID }

    public fun create_old(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (currency, treasury_cap) = coin_registry::new_currency<Old>(
            registry,
            9,
            b"UP".to_string(),
            b"Upgrade".to_string(),
            b"".to_string(),
            b"".to_string(),
            ctx,
        );
        finish(currency, treasury_cap, b, ctx);
    }

    public fun create_one<A>(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (currency, treasury_cap) = coin_registry::new_currency<One<A>>(
            registry,
            9,
            b"UP".to_string(),
            b"Upgrade".to_string(),
            b"".to_string(),
            b"".to_string(),
            ctx,
        );
        finish(currency, treasury_cap, b, ctx);
    }

    // Fresh IDs in order: TreasuryCap, ComplianceCap, MetadataCap, A's Coin, B's Coin, B's Wrapper,
    // A's Wrapper, Name, B's Box, A's Box.
    fun finish<T>(
        mut currency: CurrencyInitializer<T>,
        mut treasury_cap: TreasuryCap<T>,
        b: address,
        ctx: &mut TxContext,
    ) {
        let cap = currency.make_compliance_regulated(true, ctx);
        let metadata_cap = currency.finalize(ctx);
        let mut coin = treasury_cap.mint(10000, ctx);
        transfer::public_transfer(coin.split(100, ctx), b);
        coin.split(100, ctx).send_funds(b);
        transfer::transfer(Wrapper { id: object::new(ctx), coin: coin.split(10, ctx) }, b);
        transfer::transfer(
            Wrapper { id: object::new(ctx), coin: coin.split(10, ctx) },
            ctx.sender(),
        );
        transfer::transfer(
            Name { id: object::new(ctx), name: type_name::with_defining_ids<T>().into_string() },
            ctx.sender(),
        );
        let mut box = Box { id: object::new(ctx) };
        df::add(&mut box.id, 0u64, coin.split(10, ctx).into_balance());
        transfer::transfer(box, b);
        let mut box = Box { id: object::new(ctx) };
        df::add(&mut box.id, 0u64, coin.split(10, ctx).into_balance());
        transfer::transfer(box, ctx.sender());
        transfer::public_transfer(coin, ctx.sender());
        transfer::public_transfer(cap, ctx.sender());
        transfer::public_transfer(metadata_cap, ctx.sender());
        transfer::public_freeze_object(treasury_cap);
    }

    public fun split_wrapped<T>(
        wrapper: &mut Wrapper<T>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext,
    ) {
        transfer::public_transfer(wrapper.coin.split(amount, ctx), recipient);
    }

    public fun send_wrapped_funds<T>(
        wrapper: &mut Wrapper<T>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext,
    ) {
        wrapper.coin.split(amount, ctx).send_funds(recipient);
    }

    public fun give_wrapped<T>(wrapper: Wrapper<T>, recipient: address) {
        transfer::transfer(wrapper, recipient);
    }

    public fun peek_boxed<T>(box: &Box): u64 {
        df::borrow<u64, Balance<T>>(&box.id, 0).value()
    }

    public fun rebox<T>(box: &mut Box) {
        let balance: Balance<T> = df::remove(&mut box.id, 0u64);
        df::add(&mut box.id, 1u64, balance);
    }

    // First defined in version 2.
    public struct New has key { id: UID }

    public fun create_new(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (currency, treasury_cap) = coin_registry::new_currency<New>(
            registry,
            9,
            b"UP".to_string(),
            b"Upgrade".to_string(),
            b"".to_string(),
            b"".to_string(),
            ctx,
        );
        finish(currency, treasury_cap, b, ctx);
    }

    public fun version(): u64 { 3 }
}

//# run V3::m::create_one --type-args V3::m::New --args object(0xc) @B --sender A

//# create-checkpoint

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(4,1) @B --type-args V2::m::One<V3::m::New> --sender A

//# programmable --sender A --inputs object(0xcf) object(4,1) @B @A
//> 0: sui::coin_regulation::issue_seize_auth<V2::m::One<V3::m::New>>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<V2::m::One<V3::m::New>>(Result(0), Input(3))

//# view-object 7,0

//# advance-epoch

// Address balance seize, with the type named through the later package IDs.
//# programmable --sender A --inputs seize<sui::balance::Balance<V2::m::One<V3::m::New>>>(40,@B,object(7,0)) object(7,0) @A
//> 0: sui::balance::redeem_funds<V2::m::One<V3::m::New>>(Input(0));
//> 1: sui::balance::send_funds<V2::m::One<V3::m::New>>(Result(0), Input(2));

// Address balance seize, with the type named by its defining IDs.
//# programmable --sender A --inputs seize<sui::balance::Balance<V1::m::One<V2::m::New>>>(40,@B,object(7,0)) object(7,0) @A
//> 0: sui::balance::redeem_funds<V1::m::One<V2::m::New>>(Input(0));
//> 1: sui::balance::send_funds<V1::m::One<V2::m::New>>(Result(0), Input(2));

// Coin seize.
//# programmable --sender A --inputs object(4,4) object(7,0) 40 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// Unfreezing waits for an epoch after the SeizeAuth destroy, so this aborts.
//# programmable --sender A --inputs object(0xcf) object(4,1) object(7,0) @B object(4,4) @A
//> 0: sui::coin_regulation::destroy_seize_auth<V2::m::One<V3::m::New>>(Input(0), Input(2));
//> 1: sui::coin_regulation::unfreeze_address<V2::m::One<V3::m::New>>(Input(0), Input(1), Input(3));
//> TransferObjects([Input(4)], Input(5))

//# run sui::coin_regulation::destroy_seize_auth --args object(0xcf) object(7,0) --type-args V2::m::One<V3::m::New> --sender A

//# advance-epoch

//# run sui::coin_regulation::unfreeze_address --args object(0xcf) object(4,1) @B --type-args V2::m::One<V3::m::New> --sender A

// Once unfrozen, B can move the coin.
//# programmable --sender B --inputs object(4,4) @A
//> TransferObjects([Input(0)], Input(1))

//# view-object 4,4
