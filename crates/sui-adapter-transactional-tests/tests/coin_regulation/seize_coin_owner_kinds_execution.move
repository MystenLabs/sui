// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// A SeizeAuth authorizes a party Coin by its owner and a shared Coin by its ID. Immutable and
// object-owned Coins cannot be seized. A SeizeAuth for the ID of the sender's own Coin lifts that
// ID's freeze. Simulator mode skips the signing check, so execution decides.

//# init --accounts A B C --addresses test=0x0 --simulator --enable-feature-flags create_freeze_list --enable-feature-flags enable_coin_regulation

//# publish --sender A
module test::regulated_coin;

use sui::coin::Coin;
use sui::coin_registry;
use sui::dynamic_object_field as dof;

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
    let coin: Coin<REGULATED_COIN> = treasury_cap.mint(10000, ctx);
    transfer::public_transfer(coin, ctx.sender());
    transfer::public_transfer(cap, ctx.sender());
    transfer::public_transfer(metadata_cap, ctx.sender());
    transfer::public_freeze_object(treasury_cap);
}

public struct Parent has key {
    id: UID,
}

public fun new_parent(coin: Coin<REGULATED_COIN>, ctx: &mut TxContext) {
    let mut parent = Parent { id: object::new(ctx) };
    dof::add(&mut parent.id, 0u64, coin);
    transfer::transfer(parent, ctx.sender());
}

public fun child_address(parent: &Parent): address {
    object::id_address(dof::borrow<u64, Coin<REGULATED_COIN>>(&parent.id, 0))
}

public fun take(parent: &mut Parent, amount: u64, ctx: &mut TxContext): Coin<REGULATED_COIN> {
    dof::borrow_mut<u64, Coin<REGULATED_COIN>>(&mut parent.id, 0).split(amount, ctx)
}

public fun put(parent: &mut Parent, coin: Coin<REGULATED_COIN>) {
    dof::borrow_mut<u64, Coin<REGULATED_COIN>>(&mut parent.id, 0).join(coin);
}

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,2) --type-args test::regulated_coin::REGULATED_COIN --sender A

// Setup: a party Coin owned by C.
//# programmable --sender A --inputs object(1,5) 100 @C
//> 0: SplitCoins(Input(0), [Input(1)]);
//> 1: sui::party::single_owner(Input(2));
//> sui::transfer::public_party_transfer<sui::coin::Coin<test::regulated_coin::REGULATED_COIN>>(Result(0), Result(1))

// Setup: a shared Coin.
//# programmable --sender A --inputs object(1,5) 100
//> 0: SplitCoins(Input(0), [Input(1)]);
//> sui::transfer::public_share_object<sui::coin::Coin<test::regulated_coin::REGULATED_COIN>>(Result(0))

// Setup: an immutable Coin.
//# programmable --sender A --inputs object(1,5) 100
//> 0: SplitCoins(Input(0), [Input(1)]);
//> sui::transfer::public_freeze_object<sui::coin::Coin<test::regulated_coin::REGULATED_COIN>>(Result(0))

// Setup: a Coin owned by a dynamic object field of A's parent.
//# programmable --sender A --inputs object(1,5) 100
//> 0: SplitCoins(Input(0), [Input(1)]);
//> test::regulated_coin::new_parent(Result(0))

// Setup: a Coin of A.
//# programmable --sender A --inputs object(1,5) 100 @A
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Each freeze below issues A a SeizeAuth for the frozen address.
//# programmable --sender A --inputs object(0xcf) object(1,3) @C @A
//> 0: sui::coin_regulation::freeze_address<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> 1: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(1), Input(3))

//# programmable --sender A --inputs object(0xcf) object(1,3) object(4,0) @A
//> 0: sui::object::id_address<sui::coin::Coin<test::regulated_coin::REGULATED_COIN>>(Input(2));
//> 1: sui::coin_regulation::freeze_address<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Result(0));
//> 2: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Result(0));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(2), Input(3))

//# programmable --sender A --inputs object(0xcf) object(1,3) object(5,0) @A
//> 0: sui::object::id_address<sui::coin::Coin<test::regulated_coin::REGULATED_COIN>>(Input(2));
//> 1: sui::coin_regulation::freeze_address<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Result(0));
//> 2: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Result(0));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(2), Input(3))

//# programmable --sender A --inputs object(0xcf) object(1,3) object(6,1) @A
//> 0: test::regulated_coin::child_address(Input(2));
//> 1: sui::coin_regulation::freeze_address<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Result(0));
//> 2: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Result(0));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(2), Input(3))

//# programmable --sender A --inputs object(0xcf) object(1,3) object(7,0) @A
//> 0: sui::object::id_address<sui::coin::Coin<test::regulated_coin::REGULATED_COIN>>(Input(2));
//> 1: sui::coin_regulation::freeze_address<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Result(0));
//> 2: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Result(0));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(2), Input(3))

//# advance-epoch

// The party Coin is seized by its owner and keeps its owner.
//# programmable --sender A --inputs object(3,0) object(8,0) 30 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

//# view-object 3,0

// The shared Coin is seized by its ID.
//# programmable --sender A --inputs object(4,0) object(9,0) 30 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// The immutable Coin cannot be seized.
//# programmable --sender A --inputs object(5,0) object(10,0) 30 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// The object-owned Coin cannot be an input.
//# programmable --sender A --inputs object(6,0) object(11,0) 30 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// A's own Coin, whose ID is frozen.
//# programmable --sender A --inputs object(7,0) object(12,0) 30 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// The seizer transfers the party Coin to itself.
//# programmable --sender A --inputs object(3,0) object(8,0) @A
//> TransferObjects([Input(0)], Input(2))

//# view-object 3,0

// The seizer merges the shared Coin into its own, which deletes it.
//# programmable --sender A --inputs object(1,5) object(4,0) object(9,0)
//> MergeCoins(Input(0), [Input(1)])
