// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Seizes from the account of an object that another address owns, and of a shared object.

//# init --accounts A B --addresses test=0x0 vault=0x0 shared=0x0

//# publish --sender A
module test::regulated_coin;

use sui::balance;
use sui::coin_registry;

public struct REGULATED_COIN has drop {}

public struct Vault has key {
    id: UID,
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
    transfer::public_freeze_object(treasury_cap);
}

public fun new_vault(ctx: &mut TxContext) {
    transfer::transfer(Vault { id: object::new(ctx) }, ctx.sender());
}

public fun new_shared_vault(ctx: &mut TxContext) {
    transfer::share_object(Vault { id: object::new(ctx) });
}

public fun withdraw_to(vault: &mut Vault, amount: u64, recipient: address) {
    let withdrawal = balance::withdraw_funds_from_object<REGULATED_COIN>(&mut vault.id, amount);
    balance::redeem_funds(withdrawal).send_funds(recipient);
}

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,2) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# run test::regulated_coin::new_vault --sender B

//# run test::regulated_coin::new_shared_vault --sender B

//# set-address vault object(3,0)

//# set-address shared object(4,0)

//# programmable --sender A --inputs object(1,5) 100 @vault @shared
//> 0: SplitCoins(Input(0), [Input(1), Input(1)]);
//> 1: sui::coin::send_funds<test::regulated_coin::REGULATED_COIN>(NestedResult(0,0), Input(2));
//> sui::coin::send_funds<test::regulated_coin::REGULATED_COIN>(NestedResult(0,1), Input(3))

//# create-checkpoint

//# programmable --sender A --inputs object(0xcf) object(1,3) @vault @shared @A
//> 0: sui::coin_regulation::freeze_address<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> 1: sui::coin_regulation::freeze_address<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(3));
//> 2: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> 3: sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(2), Input(4));
//> 4: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(3));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(4), Input(4))

//# view-object 9,0

//# view-object 9,1

//# advance-epoch

//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(40,@vault,object(9,0)) object(9,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(40,@shared,object(9,1)) object(9,1) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

//# create-checkpoint

// Signing rejects the frozen shared object as an input, even beside its own seize.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@shared,object(9,1)) object(9,1) object(4,0) 10 @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(4));
//> test::regulated_coin::withdraw_to(Input(2), Input(3), Input(4))
