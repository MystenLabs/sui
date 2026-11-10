// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Seizing from a Coin whose own ID is frozen. The frozen ID blocks the coin's owner even after the
// owner is unfrozen.

//# init --accounts A B --addresses test=0x0 --enable-feature-flags create_freeze_list --enable-feature-flags enable_coin_regulation

//# publish --sender A
module test::regulated_coin;

use sui::coin::Coin;
use sui::coin_registry;
use sui::coin_regulation::{ComplianceCap, FreezeList};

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

public fun freeze_coin_id(
    list: &mut FreezeList,
    cap: &mut ComplianceCap<REGULATED_COIN>,
    coin: &Coin<REGULATED_COIN>,
    ctx: &mut TxContext,
) {
    let addr = object::id_address(coin);
    list.freeze_address(cap, addr, ctx);
    list.issue_seize_auth(cap, addr, ctx).transfer_seize_auth(ctx.sender());
}

public fun unfreeze_coin_id(
    list: &mut FreezeList,
    cap: &mut ComplianceCap<REGULATED_COIN>,
    coin: &Coin<REGULATED_COIN>,
    ctx: &mut TxContext,
) {
    list.unfreeze_address(cap, object::id_address(coin), ctx);
}

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,2) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(0xcf) object(1,3) object(1,5) 100 @B
//> 0: SplitCoins(Input(2), [Input(3)]);
//> 1: test::regulated_coin::freeze_coin_id(Input(0), Input(1), Result(0));
//> TransferObjects([Result(0)], Input(4))

//# advance-epoch

//# programmable --sender A --inputs object(3,0) object(3,1) 10 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

//# view-object 3,0

// The frozen coin ID blocks its unfrozen owner.
//# programmable --sender B --inputs object(3,0) 1 @A
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @B --type-args test::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(0xcf) object(1,3) @B @A
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

//# advance-epoch

// B's SeizeAuth does not lift the freeze of the coin's ID.
//# programmable --sender A --inputs object(3,0) object(9,0) 1 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// Neither address can be unfrozen in the transaction that destroys its SeizeAuth.
//# programmable --sender A --inputs object(0xcf) object(1,3) object(3,1) object(9,0) @B object(3,0) @A
//> 0: sui::coin_regulation::destroy_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(2));
//> 1: sui::coin_regulation::destroy_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(3));
//> 2: sui::coin_regulation::unfreeze_address<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(4));
//> 3: test::regulated_coin::unfreeze_coin_id(Input(0), Input(1), Input(5));
//> TransferObjects([Input(5)], Input(6))

//# run sui::coin_regulation::destroy_seize_auth --args object(0xcf) object(9,0) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# advance-epoch

//# run sui::coin_regulation::unfreeze_address --args object(0xcf) object(1,3) @B --type-args test::regulated_coin::REGULATED_COIN --sender A

// Unfreezing only the owner leaves the coin ID frozen.
//# programmable --sender B --inputs object(3,0) 1 @A
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// The seizer transfers the coin to itself.
//# programmable --sender A --inputs object(3,0) object(3,1) @A
//> TransferObjects([Input(0)], Input(2))

//# view-object 3,0
