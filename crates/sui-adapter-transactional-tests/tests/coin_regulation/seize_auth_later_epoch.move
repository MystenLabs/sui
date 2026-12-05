// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// A live SeizeAuth, in an epoch after the freeze, lifts its frozen address's freeze for its type.

//# init --accounts A B --addresses test=0x0

//# publish --sender A
module test::regulated_coin;

use sui::coin;
use sui::coin_registry;
use sui::dynamic_field;

public struct REGULATED_COIN has drop {}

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
    transfer::public_freeze_object(treasury_cap);
}

public struct Wrapper has key {
    id: UID,
}

public fun wrap(coin: coin::Coin<REGULATED_COIN>, recipient: address, ctx: &mut TxContext) {
    let mut id = object::new(ctx);
    dynamic_field::add(&mut id, 0u8, coin);
    transfer::transfer(Wrapper { id }, recipient);
}

fun coin_mut(wrapper: &mut Wrapper): &mut coin::Coin<REGULATED_COIN> {
    dynamic_field::borrow_mut(&mut wrapper.id, 0u8)
}

public fun split_wrapped(
    wrapper: &mut Wrapper,
    amount: u64,
    recipient: address,
    ctx: &mut TxContext,
) {
    transfer::public_transfer(wrapper.coin_mut().split(amount, ctx), recipient);
}

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,2) --type-args test::regulated_coin::REGULATED_COIN --sender A

// Setup: B's Coin.
//# programmable --sender A --inputs object(1,5) 100 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Setup: B's Wrapper, whose dynamic field hides the coin type from signing.
//# programmable --sender A --inputs object(1,5) 100 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> test::regulated_coin::wrap(Result(0), Input(2))

// Setup: B's address balance.
//# programmable --sender A --inputs object(1,5) 100 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> sui::coin::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

//# create-checkpoint

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @B --type-args test::regulated_coin::REGULATED_COIN --sender A

// Setup: a SeizeAuth for B held by A.
//# programmable --sender A --inputs object(0xcf) object(1,3) @B @A
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

// Setup: a SeizeAuth for B held by B.
//# programmable --sender A --inputs object(0xcf) object(1,3) @B
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

//# advance-epoch

// Control showing that A's SeizeAuth is live in this epoch.
//# programmable --sender A --inputs object(3,0) object(8,0) 10 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// Frozen recipient of a Coin, live SeizeAuth unused.
//# programmable --sender A --inputs object(8,0) object(1,5) 1 @B
//> 0: SplitCoins(Input(1), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// Frozen recipient of funds, live SeizeAuth unused.
//# programmable --sender A --inputs object(8,0) object(1,5) 1 @B
//> 0: SplitCoins(Input(1), [Input(2)]);
//> sui::coin::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

// A seize of B's coin plus a transfer of A's coin to B.
//# programmable --sender A --inputs object(3,0) object(8,0) object(1,5) 1 @A @B
//> 0: SplitCoins(Input(0), [Input(3)]);
//> 1: SplitCoins(Input(2), [Input(3)]);
//> 2: TransferObjects([Result(0)], Input(4));
//> TransferObjects([Result(1)], Input(5))

// A seize of B's coin whose split-off part returns to B.
//# programmable --sender A --inputs object(3,0) object(8,0) 1 @B
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// The split-off part returns to B's address balance.
//# programmable --sender A --inputs object(3,0) object(8,0) 1 @B
//> 0: SplitCoins(Input(0), [Input(2)]);
//> sui::coin::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

// An address-balance seize from B sent back to B.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(8,0)) object(8,0) @B
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

// Frozen sender that only execution sees, own live SeizeAuth.
//# programmable --sender B --inputs object(9,0) object(4,0) 1 @A
//> 0: test::regulated_coin::split_wrapped(Input(1), Input(2), Input(3))

// Rejected: frozen sender spending its own Coin, own live SeizeAuth.
//# programmable --sender B --inputs object(9,0) object(3,0) 1 @A
//> 0: SplitCoins(Input(1), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// Rejected: frozen sender seizing its own address balance.
//# programmable --sender B --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(9,0)) object(9,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

// Control showing that the address-balance seize itself still works.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(8,0)) object(8,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

// Rejected: frozen sender withdrawing its own address balance without a seize, own live SeizeAuth.
//# programmable --sender B --inputs withdraw<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(1) object(9,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));
