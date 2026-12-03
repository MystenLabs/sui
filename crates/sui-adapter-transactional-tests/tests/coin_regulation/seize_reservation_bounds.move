// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// A seizing transaction may split from the frozen address up to its seize's reservation, redeemed or not.

//# init --accounts A --addresses test=0x0 vault=0x0 vault2=0x0

//# publish --sender A
module test::regulated_coin;

use sui::balance::{Self, Balance};
use sui::coin::Coin;
use sui::coin_registry;
use sui::funds_accumulator::Withdrawal;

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

public fun withdrawal(vault: &mut Vault, amount: u64): Withdrawal<Balance<REGULATED_COIN>> {
    balance::withdraw_funds_from_object(&mut vault.id, amount)
}

public fun withdraw_to(vault: &mut Vault, amount: u64, recipient: address) {
    balance::redeem_funds(vault.withdrawal(amount)).send_funds(recipient);
}

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,2) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# run test::regulated_coin::new_vault --sender A

//# run test::regulated_coin::new_vault --sender A

//# programmable --sender A --inputs object(3,0) object(4,0) object(1,5) 200 100
//> 0: SplitCoins(Input(2), [Input(3), Input(4)]);
//> 1: test::regulated_coin::fund(Input(0), NestedResult(0,0));
//> 2: test::regulated_coin::fund(Input(1), NestedResult(0,1));

//# create-checkpoint

//# set-address vault object(3,0)

//# set-address vault2 object(4,0)

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @vault --type-args test::regulated_coin::REGULATED_COIN --sender A

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @vault2 --type-args test::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(0xcf) object(1,3) @vault @A
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

//# programmable --sender A --inputs object(0xcf) object(1,3) @vault2 @A
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

//# advance-epoch

// Denied: the redeemed seize and the runtime withdrawal split 80 against a reservation of 40.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(40,@vault,object(11,0)) object(11,0) @A object(3,0) 40
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));
//> test::regulated_coin::withdraw_to(Input(3), Input(4), Input(2))

// Denied: 60 of the seize and 41 from the object exceed the reservation of 100 by one.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(100,@vault,object(11,0)) object(11,0) @A object(3,0) 60u256 41
//> 0: sui::funds_accumulator::withdrawal_split<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(Input(0), Input(4));
//> 1: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Result(0));
//> 2: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(1), Input(2));
//> test::regulated_coin::withdraw_to(Input(3), Input(5), Input(2))

// Denied: a reservation from vault does not cover a split from vault2.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@vault,object(11,0)) object(11,0) object(12,0) object(4,0) 10 @A
//> test::regulated_coin::withdraw_to(Input(3), Input(4), Input(5))

// A seize that no command redeems splits nothing.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(200,@vault,object(11,0)) object(11,0) @A
//> sui::tx_context::sender()

// 60 of the seize and 40 from the object fill the reservation of 100.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(100,@vault,object(11,0)) object(11,0) @A object(3,0) 60u256 40
//> 0: sui::funds_accumulator::withdrawal_split<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(Input(0), Input(4));
//> 1: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Result(0));
//> 2: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(1), Input(2));
//> test::regulated_coin::withdraw_to(Input(3), Input(5), Input(2))

//# create-checkpoint

//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(101,@vault,object(11,0)) object(11,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

// A runtime withdrawal joined into part of the seize is redeemed as one split within the reservation.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(50,@vault,object(11,0)) object(11,0) @A object(3,0) 30u256 20
//> 0: sui::funds_accumulator::withdrawal_split<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(Input(0), Input(4));
//> 1: test::regulated_coin::withdrawal(Input(3), Input(5));
//> 2: sui::funds_accumulator::withdrawal_join<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(Result(0), Result(1));
//> 3: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Result(0));
//> 4: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(3), Input(2));

//# create-checkpoint

//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(51,@vault,object(11,0)) object(11,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

// An unredeemed seize covers a runtime withdrawal of its whole reservation.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(50,@vault,object(11,0)) object(11,0) @A object(3,0) 50
//> test::regulated_coin::withdraw_to(Input(3), Input(4), Input(2))

//# create-checkpoint

//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(1,@vault,object(11,0)) object(11,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));
