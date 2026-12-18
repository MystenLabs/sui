// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// A SeizeAuth authorizes a seize only as an input, never as a Receiving input, and a transaction
// with a SeizeAuth input may not have Receiving inputs. One sent to an object's ID authorizes
// nothing, and its frozen address cannot be unfrozen while it exists.

//# init --accounts A B --addresses test=0x0 vault=0x0 shared=0x0

//# publish --sender A
module test::regulated_coin;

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

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,2) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# run test::regulated_coin::new_vault --sender A

//# programmable --sender A --inputs object(1,5) 100
//> 0: SplitCoins(Input(0), [Input(1)]);
//> sui::transfer::public_share_object<sui::coin::Coin<test::regulated_coin::REGULATED_COIN>>(Result(0))

//# programmable --sender A --inputs object(1,5) 100 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> sui::coin::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

//# create-checkpoint

//# set-address vault object(3,0)

//# set-address shared object(4,0)

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @B --type-args test::regulated_coin::REGULATED_COIN --sender A

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @shared --type-args test::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(0xcf) object(1,3) @B @A
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

//# programmable --sender A --inputs object(0xcf) object(1,3) @shared @A
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

// A SeizeAuth for B, sent to the vault's ID.
//# programmable --sender A --inputs object(0xcf) object(1,3) @B @vault
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

//# advance-epoch

// Denied: the vault, not A, owns the SeizeAuth.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(13,0)) object(13,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

// Denied: a Receiving SeizeAuth authorizes no balance seize.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(13,0)) receiving(13,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

// Denied: A's own SeizeAuth as an input bars the Receiving input.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(11,0)) object(11,0) receiving(13,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

// Denied: a Receiving SeizeAuth does not lift the freeze of the shared coin's ID.
//# programmable --sender A --inputs receiving(12,0) object(4,0) 1 @A
//> 0: SplitCoins(Input(1), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// Each SeizeAuth, as an input, authorizes its seize.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(11,0)) object(11,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

//# programmable --sender A --inputs object(12,0) object(4,0) 1 @A
//> 0: SplitCoins(Input(1), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

//# run sui::coin_regulation::destroy_seize_auth --args object(0xcf) object(11,0) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# advance-epoch

// Aborts: the vault's SeizeAuth for B is outstanding.
//# run sui::coin_regulation::unfreeze_address --args object(0xcf) object(1,3) @B --type-args test::regulated_coin::REGULATED_COIN --sender A
