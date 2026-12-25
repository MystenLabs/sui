// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// A one-time-witness coin made in version 1 of its package, before the upgrade.
// After the upgrade, every transaction names the coin type through the version 2 package ID.
// Signing and execution find the type by its defining ID. B is frozen, then the coin is paused.
// Every transfer that involves B, and every transfer after the pause, is denied.
// Objects: 1,1 is the TreasuryCap, 1,3 is the ComplianceCap, 1,5 is A's Coin, 3,0 is B's Coin,
// 6,0 is B's Wrapper, and 7,0 is A's Wrapper.

//# init --accounts A B C --addresses V1=0x0 V2=0x0

//# publish --upgradeable --sender A
#[allow(unused)]
module V1::regulated_coin {
    use sui::coin::Coin;
    use sui::coin_registry;

    public struct REGULATED_COIN has drop {}

    public struct Wrapper has key {
        id: UID,
        coin: Coin<REGULATED_COIN>,
    }

    fun init(otw: REGULATED_COIN, ctx: &mut TxContext) {
        let (mut currency, mut treasury_cap) = coin_registry::new_currency_with_otw(
            otw,
            9,
            b"RC".to_string(),
            b"REGULATED_COIN".to_string(),
            b"A new regulated coin".to_string(),
            b"".to_string(),
            ctx,
        );
        let cap = currency.make_compliance_regulated(true, ctx);
        let metadata_cap = currency.finalize(ctx);
        let coin = treasury_cap.mint(10000, ctx);
        transfer::public_transfer(coin, ctx.sender());
        transfer::public_transfer(cap, ctx.sender());
        transfer::public_transfer(metadata_cap, ctx.sender());
        transfer::public_transfer(treasury_cap, ctx.sender());
    }
}

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,2) --type-args V1::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(1,5) 100 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

//# upgrade --package V1 --upgrade-capability 1,6 --sender A
module V2::regulated_coin {
    use sui::coin::{Coin, TreasuryCap};
    use sui::dynamic_field as df;

    public struct REGULATED_COIN has drop {}

    public struct Wrapper has key {
        id: UID,
        coin: Coin<REGULATED_COIN>,
    }

    // Holds a `Balance<REGULATED_COIN>` in the dynamic field `0u64`, so the coin type is not in its
    // own type.
    public struct Box has key { id: UID }

    public fun wrap(coin: Coin<REGULATED_COIN>, recipient: address, ctx: &mut TxContext) {
        transfer::transfer(Wrapper { id: object::new(ctx), coin }, recipient);
    }

    public fun split_wrapped(
        wrapper: &mut Wrapper,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext,
    ) {
        transfer::public_transfer(wrapper.coin.split(amount, ctx), recipient);
    }

    public fun send_wrapped_funds(
        wrapper: &mut Wrapper,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext,
    ) {
        wrapper.coin.split(amount, ctx).send_funds(recipient);
    }

    public fun mint_funds(cap: &mut TreasuryCap<REGULATED_COIN>, amount: u64, recipient: address) {
        cap.mint_balance(amount).send_funds(recipient);
    }

    public fun mint_boxed(
        cap: &mut TreasuryCap<REGULATED_COIN>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext,
    ) {
        let mut box = Box { id: object::new(ctx) };
        df::add(&mut box.id, 0u64, cap.mint_balance(amount));
        transfer::transfer(box, recipient);
    }
}

//# programmable --sender A --inputs object(1,5) 100 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> sui::coin::send_funds<V2::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

//# programmable --sender B --inputs object(3,0) 10 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> V2::regulated_coin::wrap(Result(0), Input(2))

//# programmable --sender A --inputs object(1,5) 10 @A
//> 0: SplitCoins(Input(0), [Input(1)]);
//> V2::regulated_coin::wrap(Result(0), Input(2))

//# create-checkpoint

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @B --type-args V2::regulated_coin::REGULATED_COIN --sender A

// Frozen sender: Coin.
//# programmable --sender B --inputs object(3,0) 1 @A
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Frozen sender: address balance named through version 2. Balances are keyed by defining IDs, so
// this names an empty balance and the funds check rejects it.
//# programmable --sender B --inputs withdraw<sui::balance::Balance<V2::regulated_coin::REGULATED_COIN>>(1) @A
//> 0: sui::balance::redeem_funds<V2::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<V2::regulated_coin::REGULATED_COIN>(Result(0), Input(1));

// Frozen sender: address balance, with the type named by its defining ID.
//# programmable --sender B --inputs withdraw<sui::balance::Balance<V1::regulated_coin::REGULATED_COIN>>(1) @A
//> 0: sui::balance::redeem_funds<V1::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<V1::regulated_coin::REGULATED_COIN>(Result(0), Input(1));

// Frozen sender: address balance funded from a Coin held in an object.
//# run V2::regulated_coin::send_wrapped_funds --args object(6,0) 1 @A --sender B

// Frozen recipient: Coin.
//# programmable --sender A --inputs object(1,5) 1 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Frozen recipient: minted funds, so the coin type is read only from the deposit.
//# run V2::regulated_coin::mint_funds --args object(1,1) 1 @B --sender A

// Frozen recipient: a new object holding minted funds in a dynamic field, so the coin type is
// read only from that field.
//# run V2::regulated_coin::mint_boxed --args object(1,1) 1 @B --sender A

// Control: an unfrozen recipient is allowed.
//# programmable --sender A --inputs object(1,5) 1 @C
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

//# run sui::coin_regulation::enable_global_pause --args object(0xcf) object(1,3) --type-args V2::regulated_coin::REGULATED_COIN --sender A

// Paused: Coin input, no frozen address involved.
//# programmable --sender A --inputs object(1,5) 1 @C
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Paused: Coin held in an object, no frozen address involved.
//# run V2::regulated_coin::split_wrapped --args object(7,0) 1 @C --sender A
