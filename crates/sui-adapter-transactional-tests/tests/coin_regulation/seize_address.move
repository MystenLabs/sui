// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Seizing a frozen address's balance with a FrozenAddress withdrawal.

//# init --accounts A B C --addresses test=0x0 --enable-feature-flags create_freeze_list --enable-feature-flags enable_coin_regulation

//# publish --sender A
module test::regulated_coin;

use sui::coin;

public struct REGULATED_COIN has drop {}

#[allow(deprecated_usage)]
fun init(otw: REGULATED_COIN, ctx: &mut TxContext) {
    let (mut treasury_cap, deny_cap, metadata) = coin::create_regulated_currency_v2(
        otw,
        9,
        b"RC",
        b"REGULATED_COIN",
        b"A new regulated coin",
        option::none(),
        true,
        ctx,
    );
    let coin = coin::mint(&mut treasury_cap, 10000, ctx);
    transfer::public_transfer(coin, ctx.sender());
    transfer::public_transfer(deny_cap, ctx.sender());
    transfer::public_freeze_object(treasury_cap);
    transfer::public_freeze_object(metadata);
}

//# run sui::coin_registry::migrate_legacy_metadata --args object(0xc) object(1,2) --type-args test::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(1,5) 100 @B
//> 0: SplitCoins(Input(0), [Input(1)]);
//> sui::coin::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

//# programmable --sender A --inputs object(1,5) 100 @C
//> 0: SplitCoins(Input(0), [Input(1)]);
//> sui::coin::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2))

//# programmable --sender A --inputs 100 @B
//> 0: SplitCoins(Gas, [Input(0)]);
//> sui::coin::send_funds<sui::sui::SUI>(Result(0), Input(1))

//# create-checkpoint

//# run sui::coin::deny_list_v2_add --args object(0x403) object(1,3) @B --type-args test::regulated_coin::REGULATED_COIN --sender A

//# programmable --sender A --inputs object(2,0) object(0xcf) object(0x403) object(1,3) vector[@B] @A
//> 0: sui::coin_registry::migrate_to_compliance_cap<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2), Input(3), Input(4));
//> TransferObjects([Result(0)], Input(5))

//# programmable --sender A --inputs object(0xcf) object(1,3) @B @A
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

// Migration records its epoch as B's freeze epoch.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(40,@B,object(9,0)) object(9,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

//# advance-epoch

//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(40,@B,object(9,0)) object(9,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

// B also holds SUI, so the withdrawal fails on the SeizeAuth's type rather than on funds.
//# programmable --sender A --inputs seize<sui::balance::Balance<sui::sui::SUI>>(10,@B,object(9,0)) object(9,0) @A
//> 0: sui::balance::redeem_funds<sui::sui::SUI>(Input(0));
//> 1: sui::balance::send_funds<sui::sui::SUI>(Result(0), Input(2));

// C also holds a balance, so the withdrawal fails on the SeizeAuth's address rather than on funds.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@C,object(9,0)) object(9,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

//# programmable --sender A --inputs object(0xcf) object(1,3) @B @C
//> 0: sui::coin_regulation::issue_seize_auth<test::regulated_coin::REGULATED_COIN>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3))

// A SeizeAuth held by C does not authorize A.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(15,0)) object(15,0) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

//# programmable --sender C --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(15,0)) object(15,0) @C
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

//# view-object 9,0

//# run sui::coin_regulation::destroy_seize_auth --args object(0xcf) object(9,0) --type-args test::regulated_coin::REGULATED_COIN --sender A

// The destroyed SeizeAuth at its last version.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(9,0)) object(9,0)@9 @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

// The withdrawal names the destroyed SeizeAuth without it as an input.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(9,0)) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(1));

// C's SeizeAuth still works.
//# programmable --sender C --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(15,0)) object(15,0) @C
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

// A transaction may have one FrozenAddress withdrawal per frozen address.
//# programmable --sender C --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(5,@B,object(15,0)) seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(5,@B,object(15,0)) object(15,0) @C
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3));
//> 2: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(1));
//> 3: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(2), Input(3));

// A seize may not share a transaction with a withdrawal from the sender's own balance.
//# programmable --sender C --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(5,@B,object(15,0)) withdraw<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(1) object(15,0) @C
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(3));
//> 2: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(1));
//> 3: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(2), Input(3));

// The withdrawal names an object that is not a SeizeAuth.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(1,5)) object(1,5) @A
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

//# programmable --sender C --inputs 10000000000 @C
//> 0: SplitCoins(Gas, [Input(0)]);
//> sui::coin::send_funds<sui::sui::SUI>(Result(0), Input(1))

//# create-checkpoint

// A seize may pay gas from the sender's address balance.
//# programmable --sender C --address-balance-gas --inputs seize<sui::balance::Balance<test::regulated_coin::REGULATED_COIN>>(10,@B,object(15,0)) object(15,0) @C
//> 0: sui::balance::redeem_funds<test::regulated_coin::REGULATED_COIN>(Input(0));
//> 1: sui::balance::send_funds<test::regulated_coin::REGULATED_COIN>(Result(0), Input(2));

//# create-checkpoint

//# view-funds sui::balance::Balance<test::regulated_coin::REGULATED_COIN> B
