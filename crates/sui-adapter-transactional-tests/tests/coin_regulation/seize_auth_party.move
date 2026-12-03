// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// A SeizeAuth party-transferred to its holder is a consensus object that authorizes only that
// holder's seizes.

//# init --accounts A B C --addresses test=0x0

//# publish --sender A
module test::regulated_coin;

use sui::coin_registry;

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

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,2) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(1,5) 100 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

//# programmable --sender A --inputs object(1,5) 100 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> sui::coin::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

//# create-checkpoint

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @B --type-args test::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(0xcf) object(1,3) @B @A
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> 1: sui::party::single_owner(Input(3));
//> sui::coin_regulation::party_transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Result(1))

//# advance-epoch

//# view-object 7,0

// Rejected: C does not own the SeizeAuth.
//# programmable --sender C --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(7,0)) object(7,0) @C
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

// A seizes B's balance and coin.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(7,0)) object(7,0) object(3,0) 1 @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(4));
//> 2: SplitCoins(Input(2), [Input(3)]);
//> TransferObjects([Result(2)], Input(4))

//# run sui::coin_regulation::destroy_seize_auth --args object(0xcf) object(7,0) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# advance-epoch

//# run sui::coin_regulation::unfreeze_address --args object(0xcf) object(1,3) @B --type-args test::regulated_coin::REGULATED_COIN --sender A
