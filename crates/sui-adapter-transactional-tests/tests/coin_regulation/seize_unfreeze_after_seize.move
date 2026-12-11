// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Unfreezing waits for an epoch after the last SeizeAuth destroy, so a runtime withdrawal from a
// seized object account cannot spend the seized balance before the seize settles.

//# init --accounts A --addresses test=0x0 vault=0x0

//# publish --sender A
module test::regulated_coin;

use sui::balance;
use sui::coin::Coin;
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

public fun fund(vault: &Vault, coin: Coin<REGULATED_COIN>) {
    coin.send_funds(vault.id.to_address());
}

public fun withdraw_to(vault: &mut Vault, amount: u64, recipient: address) {
    let withdrawal = balance::withdraw_funds_from_object<REGULATED_COIN>(&mut vault.id, amount);
    balance::redeem_funds(withdrawal).send_funds(recipient);
}

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,2) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# run test::regulated_coin::new_vault --sender A

//# programmable --sender A --inputs object(3,0) object(1,5) 100
//> 0: SplitCoins(Input(1), [Input(2)]);
//> 1: test::regulated_coin::fund(Input(0), Result(0));

//# create-checkpoint

//# set-address vault object(3,0)

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @vault --type-args test::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(0xcf) object(1,3) @vault @A
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

//# advance-epoch

// Seize the whole balance, destroy the SeizeAuth, and unfreeze the vault in one transaction. The
// unfreeze aborts in the epoch of the destroy.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(100,@vault,object(8,0)) object(8,0) @A object(0xcf) object(1,3) @vault
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));
//> 2: sui::coin_regulation::destroy_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(3), Input(1));
//> sui::coin_regulation::unfreeze_address<test::regulated_coin::REGULATED_COIN>(Input(3), Input(4), Input(5))

// Seize the whole balance and destroy the SeizeAuth.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(100,@vault,object(8,0)) object(8,0) @A object(0xcf)
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));
//> sui::coin_regulation::destroy_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(3), Input(1))

//# run sui::coin_regulation::unfreeze_address --args object(0xcf) object(1,3) @vault --type-args test::regulated_coin::REGULATED_COIN --sender A

// The vault is still frozen, so a runtime withdrawal cannot overdraw it before the seize settles.
//# programmable --sender A --inputs object(3,0) 100 @A
//> test::regulated_coin::withdraw_to(Input(0), Input(1), Input(2))

//# create-checkpoint

//# advance-epoch

//# run sui::coin_regulation::unfreeze_address --args object(0xcf) object(1,3) @vault --type-args test::regulated_coin::REGULATED_COIN --sender A

// The seize has settled, so the vault has nothing left to withdraw.
//# programmable --sender A --inputs object(3,0) 100 @A
//> test::regulated_coin::withdraw_to(Input(0), Input(1), Input(2))

//# programmable --sender A --inputs object(3,0) 0 @A
//> test::regulated_coin::withdraw_to(Input(0), Input(1), Input(2))

//# create-checkpoint

// Refreeze the vault with two SeizeAuths, and destroy them in different epochs.
//# programmable --sender A --inputs object(0xcf) object(1,3) @vault @A
//> 0: sui::coin_regulation::freeze_address<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> 1: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> 2: sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(1), Input(3));
//> 3: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(3), Input(3))

//# run sui::coin_regulation::destroy_seize_auth --args object(0xcf) object(20,0) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# advance-epoch

//# run sui::coin_regulation::destroy_seize_auth --args object(0xcf) object(20,1) --type-args test::regulated_coin::REGULATED_COIN --sender A

// Aborts: the first destroy was in the previous epoch, but the last is in this one.
//# run sui::coin_regulation::unfreeze_address --args object(0xcf) object(1,3) @vault --type-args test::regulated_coin::REGULATED_COIN --sender A

//# advance-epoch

//# run sui::coin_regulation::unfreeze_address --args object(0xcf) object(1,3) @vault --type-args test::regulated_coin::REGULATED_COIN --sender A
