// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// A version 1 type with a version 2 type argument, each named through a later package ID.
// Later transactions name the coin type as V2::m::One<V3::m::New>.
// Named by its defining IDs it is V1::m::One<V2::m::New>.
// Signing and execution find the type by its defining IDs in a Coin, an address balance, an
// object, and a dynamic field. B is frozen, then the coin is paused. Every transfer that
// involves B, and every transfer after the pause, is denied.

//# init --accounts A B C --addresses V1=0x0 V2=0x0 V3=0x0

//# publish --upgradeable --sender A
#[allow(unused)]
module V1::m {
    use sui::coin::Coin;

    public struct One<phantom A> has key { id: UID }

    public struct Wrapper<phantom T> has key {
        id: UID,
        coin: Coin<T>,
    }

    // Holds a `Balance<T>` in the dynamic field `0u64`, so the coin type is not in its own type.
    public struct Box has key { id: UID }
}

//# upgrade --package V1 --upgrade-capability 1,1 --sender A
#[allow(unused)]
module V2::m {
    use sui::coin::Coin;

    public struct One<phantom A> has key { id: UID }

    public struct Wrapper<phantom T> has key {
        id: UID,
        coin: Coin<T>,
    }

    public struct Box has key { id: UID }

    // First defined in version 2.
    public struct New has key { id: UID }
}

//# upgrade --package V2 --upgrade-capability 1,1 --sender A
#[allow(unused)]
module V3::m {
    use sui::balance::Balance;
    use sui::coin::{Coin, TreasuryCap};
    use sui::coin_registry::{Self, CoinRegistry};
    use sui::dynamic_field as df;

    public struct One<phantom A> has key { id: UID }

    public struct Wrapper<phantom T> has key {
        id: UID,
        coin: Coin<T>,
    }

    public struct Box has key { id: UID }

    public struct New has key { id: UID }

    // Fresh IDs in order: TreasuryCap, ComplianceCap, MetadataCap, A's Coin, B's Coin, A's Wrapper,
    // B's Box.
    public fun create_one<A>(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (mut currency, mut treasury_cap) = coin_registry::new_currency<One<A>>(
            registry,
            9,
            b"UP".to_string(),
            b"Upgrade".to_string(),
            b"".to_string(),
            b"".to_string(),
            ctx,
        );
        let cap = currency.make_compliance_regulated(true, ctx);
        let metadata_cap = currency.finalize(ctx);
        let mut coin = treasury_cap.mint(10000, ctx);
        transfer::public_transfer(coin.split(100, ctx), b);
        coin.split(100, ctx).send_funds(b);
        transfer::transfer(
            Wrapper { id: object::new(ctx), coin: coin.split(10, ctx) },
            ctx.sender(),
        );
        let mut box = Box { id: object::new(ctx) };
        df::add(&mut box.id, 0u64, coin.split(10, ctx).into_balance());
        transfer::transfer(box, b);
        transfer::public_transfer(coin, ctx.sender());
        transfer::public_transfer(cap, ctx.sender());
        transfer::public_transfer(metadata_cap, ctx.sender());
        transfer::public_transfer(treasury_cap, ctx.sender());
    }

    public fun give_wrapped<T>(wrapper: Wrapper<T>, recipient: address) {
        transfer::transfer(wrapper, recipient);
    }

    public fun mint_funds<T>(cap: &mut TreasuryCap<T>, amount: u64, recipient: address) {
        cap.mint_balance(amount).send_funds(recipient);
    }

    public fun mint_boxed<T>(
        cap: &mut TreasuryCap<T>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext,
    ) {
        let mut box = Box { id: object::new(ctx) };
        df::add(&mut box.id, 0u64, cap.mint_balance(amount));
        transfer::transfer(box, recipient);
    }

    public fun peek_boxed<T>(box: &Box): u64 {
        df::borrow<u64, Balance<T>>(&box.id, 0).value()
    }
}

//# run V3::m::create_one --type-args V3::m::New --args object(0xc) @B --sender A

//# create-checkpoint

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(4,1) @B --type-args V2::m::One<V3::m::New> --sender A

// Frozen sender: Coin.
//# programmable --sender B --inputs object(4,4) 1 @A
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Frozen sender: address balance named through later package IDs. Balances are keyed by
// defining IDs, so this names an empty balance and the funds check rejects it.
//# programmable --sender B --inputs withdraw<sui::balance::Balance<V2::m::One<V3::m::New>>>(1) @A
//> 0: sui::balance::redeem_funds<V2::m::One<V3::m::New>>(Input(0));
//> 1: sui::balance::send_funds<V2::m::One<V3::m::New>>(Result(0), Input(1));

// Frozen sender: address balance, with the type named by its defining IDs.
//# programmable --sender B --inputs withdraw<sui::balance::Balance<V1::m::One<V2::m::New>>>(1) @A
//> 0: sui::balance::redeem_funds<V1::m::One<V2::m::New>>(Input(0));
//> 1: sui::balance::send_funds<V1::m::One<V2::m::New>>(Result(0), Input(1));

// Frozen recipient: Coin.
//# programmable --sender A --inputs object(4,3) 1 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Frozen recipient: an object that holds the Coin.
//# run V3::m::give_wrapped --args object(4,5) @B --type-args V2::m::One<V3::m::New> --sender A

// Frozen recipient: minted funds, so the coin type is read only from the deposit.
//# run V3::m::mint_funds --args object(4,0) 1 @B --type-args V2::m::One<V3::m::New> --sender A

// Frozen recipient: a new object holding minted funds in a dynamic field, so the coin type is
// read only from that field.
//# run V3::m::mint_boxed --args object(4,0) 1 @B --type-args V2::m::One<V3::m::New> --sender A

// Frozen sender: reads a Balance held in a dynamic field.
//# run V3::m::peek_boxed --args object(4,6) --type-args V2::m::One<V3::m::New> --sender B

// Control: an unfrozen recipient is allowed.
//# programmable --sender A --inputs object(4,3) 1 @C
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

//# run sui::coin_regulation::enable_global_pause --args object(0xcf) object(4,1) --type-args V2::m::One<V3::m::New> --sender A

// Paused: Coin input, no frozen address involved.
//# programmable --sender A --inputs object(4,3) 1 @C
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Paused: an object that holds the Coin changes owner.
//# run V3::m::give_wrapped --args object(4,5) @C --type-args V2::m::One<V3::m::New> --sender A
