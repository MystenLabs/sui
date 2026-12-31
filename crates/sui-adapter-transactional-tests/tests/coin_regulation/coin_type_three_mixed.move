// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Coin type `test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>>`, made with `coin_registry::new_currency`.
// Signing and execution find the type in a Coin, an address balance, an object, and a dynamic
// field, and match it to the FreezeList state written for it. B is frozen, then the coin is paused.
// Every transfer that involves B, and every transfer after the pause, is denied.

//# init --accounts A B C --addresses test=0x0

//# publish --sender A
#[allow(unused)]
module test::shapes;

use sui::balance::Balance;
use sui::coin::{Coin, TreasuryCap};
use sui::coin_registry::{Self, CoinRegistry};
use sui::dynamic_field as df;

public struct Three<phantom A, phantom B, phantom C> has key { id: UID }
public struct Tag<phantom A> {}

public struct Wrapper<phantom T> has key {
    id: UID,
    coin: Coin<T>,
}

// Holds a `Balance<T>` in the dynamic field `0u64`, so the coin type is not in its own type.
public struct Box has key { id: UID }

// Fresh IDs in order: TreasuryCap, ComplianceCap, MetadataCap, A's Coin, B's Coin, A's Wrapper,
// B's Box.
public fun create_three<A, B, C>(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
    let (mut currency, mut treasury_cap) = coin_registry::new_currency<Three<A, B, C>>(
        registry,
        9,
        b"SH".to_string(),
        b"Shape".to_string(),
        b"".to_string(),
        b"".to_string(),
        ctx,
    );
    let cap = currency.make_compliance_regulated(true, ctx);
    let metadata_cap = currency.finalize(ctx);
    let mut coin = treasury_cap.mint(10000, ctx);
    transfer::public_transfer(coin.split(100, ctx), b);
    coin.split(100, ctx).send_funds(b);
    transfer::transfer(Wrapper { id: object::new(ctx), coin: coin.split(10, ctx) }, ctx.sender());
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

//# run test::shapes::create_three --type-args u128 vector<vector<address>> test::shapes::Tag<bool> --args object(0xc) @B --sender A

//# create-checkpoint

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(2,1) @B --type-args test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>> --sender A

// Frozen sender: Coin.
//# programmable --sender B --inputs object(2,4) 1 @A
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Frozen sender: address balance.
//# programmable --sender B --inputs withdraw<sui::balance::Balance<test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>>>>(1) @A
//> 0: sui::balance::redeem_funds<test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>>>(Input(0));
//> 1: sui::balance::send_funds<test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>>>(Result(0), Input(1));

// Frozen recipient: Coin.
//# programmable --sender A --inputs object(2,3) 1 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Frozen recipient: an object that holds the Coin.
//# run test::shapes::give_wrapped --args object(2,5) @B --type-args test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>> --sender A

// Frozen recipient: minted funds, so the coin type is read only from the deposit.
//# run test::shapes::mint_funds --args object(2,0) 1 @B --type-args test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>> --sender A

// Frozen recipient: a new object holding minted funds in a dynamic field, so the coin type is
// read only from that field.
//# run test::shapes::mint_boxed --args object(2,0) 1 @B --type-args test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>> --sender A

// Frozen sender: reads a Balance held in a dynamic field.
//# run test::shapes::peek_boxed --args object(2,6) --type-args test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>> --sender B

// Control: an unfrozen recipient is allowed.
//# programmable --sender A --inputs object(2,3) 1 @C
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

//# run sui::coin_regulation::enable_global_pause --args object(0xcf) object(2,1) --type-args test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>> --sender A

// Paused: Coin input, no frozen address involved.
//# programmable --sender A --inputs object(2,3) 1 @C
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Paused: an object that holds the Coin changes owner.
//# run test::shapes::give_wrapped --args object(2,5) @C --type-args test::shapes::Three<u128,vector<vector<address>>,test::shapes::Tag<bool>> --sender A
