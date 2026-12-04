// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

module coin_regulation_test_code::regulated_coin;

use sui::balance;
use sui::coin::{Self, Coin};
use sui::transfer::Receiving;

public struct REGULATED_COIN has drop {}

/// An object account: its ID holds a `Balance<REGULATED_COIN>` in the accumulator.
public struct Vault has key {
    id: UID,
}

const NUM_COINS: u64 = 8;

fun init(otw: REGULATED_COIN, ctx: &mut TxContext) {
    let (mut treasury_cap, deny_cap, metadata) = coin::create_regulated_currency_v2(
        otw,
        9,
        b"RC",
        b"REGULATED_COIN",
        b"A regulated coin",
        option::none(),
        true,
        ctx,
    );
    NUM_COINS.do!(|_| transfer::public_transfer(treasury_cap.mint(1_000, ctx), ctx.sender()));
    transfer::public_transfer(deny_cap, ctx.sender());
    transfer::public_freeze_object(treasury_cap);
    transfer::public_freeze_object(metadata);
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

public fun receive_coin(
    vault: &mut Vault,
    coin: Receiving<Coin<REGULATED_COIN>>,
    recipient: address,
) {
    transfer::public_transfer(transfer::public_receive(&mut vault.id, coin), recipient);
}
