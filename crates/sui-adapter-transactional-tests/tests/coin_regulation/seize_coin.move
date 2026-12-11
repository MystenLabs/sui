// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Seizing a frozen address's Coin. The seizer may split it, merge it in either direction, or
// transfer it, and coins split from it are ordinary coins.

//# init --accounts A B --addresses test=0x0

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

//# programmable --sender A --inputs @B
//> 0: sui::coin::zero<test::regulated_coin::REGULATED_COIN>();
//> TransferObjects([Result(0)], Input(0))

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @B --type-args test::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(0xcf) object(1,3) @B @A
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

// A coin seize in the freeze epoch is rejected.
//# programmable --sender A --inputs object(3,0) object(6,0) 40 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

//# advance-epoch

//# programmable --sender A --inputs object(3,0) object(6,0) 40 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// The seized coin gains value from A's coin.
//# programmable --sender A --inputs object(3,0) object(1,5) object(6,0) 10
//> 0: SplitCoins(Input(1), [Input(3)]);
//> MergeCoins(Input(0), [Result(0)])

//# view-object 3,0

// A coin split from the seized coin is an ordinary coin of A.
//# programmable --sender A --inputs object(9,0) 15 @A
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Without a SeizeAuth.
//# programmable --sender A --inputs object(3,0) 1 @A
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// The seizer merges B's coin into its own.
//# programmable --sender A --inputs object(1,5) object(3,0) object(6,0)
//> MergeCoins(Input(0), [Input(1)])

//# view-object 1,5

// The seizer transfers B's coin to itself.
//# programmable --sender A --inputs object(4,0) object(6,0) @A
//> TransferObjects([Input(0)], Input(2))

//# view-object 4,0

// B cannot be unfrozen in the transaction that destroys its last SeizeAuth.
//# programmable --sender A --inputs object(0xcf) object(1,3) object(6,0) @B
//> 0: sui::coin_regulation::destroy_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(2));
//> sui::coin_regulation::unfreeze_address<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(3))
