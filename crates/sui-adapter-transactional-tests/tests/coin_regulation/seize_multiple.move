// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Seizes across coin types and frozen addresses. A SeizeAuth<T> lifts its address's freeze only for
// T, and one transaction may seize from several frozen addresses and by coin and balance at once.

//# init --accounts A B C --addresses test=0x0 --enable-feature-flags create_freeze_list --enable-feature-flags enable_coin_regulation

//# publish --sender A
module test::coin_a {
    use sui::coin_registry;

    public struct COIN_A has drop {}

    fun init(otw: COIN_A, ctx: &mut TxContext) {
        let (mut currency, mut treasury_cap) = coin_registry::new_currency_with_otw(
            otw,
            9,
            b"A".to_string(),
            b"COIN_A".to_string(),
            b"A regulated coin".to_string(),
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
}

module test::coin_b {
    use sui::coin_registry;

    public struct COIN_B has drop {}

    fun init(otw: COIN_B, ctx: &mut TxContext) {
        let (mut currency, mut treasury_cap) = coin_registry::new_currency_with_otw(
            otw,
            9,
            b"B".to_string(),
            b"COIN_B".to_string(),
            b"A regulated coin".to_string(),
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
}

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,2) --type-args test::coin_a::COIN_A --sender A

//# run sui::coin_registry::finalize_registration --args object(0xc) receiving(1,7) --type-args test::coin_b::COIN_B --sender A

//# programmable --sender A --inputs object(1,5) object(1,10) 100 @B
//> 0: SplitCoins(Input(0), [Input(2)]);
//> 1: SplitCoins(Input(1), [Input(2)]);
//> TransferObjects([Result(0), Result(1)], Input(3))

//# programmable --sender A --inputs object(1,5) 100 @B @C
//> 0: SplitCoins(Input(0), [Input(1), Input(1)]);
//> 1: sui::coin::send_funds<test::coin_a::COIN_A>(NestedResult(0,0), Input(2));
//> sui::coin::send_funds<test::coin_a::COIN_A>(NestedResult(0,1), Input(3))

//# create-checkpoint

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @B --type-args test::coin_a::COIN_A --sender A

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,8) @B --type-args test::coin_b::COIN_B --sender A

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(1,3) @C --type-args test::coin_a::COIN_A --sender A

//# programmable --sender A --inputs object(0xcf) object(1,3) @B @A
//> 0: sui::coin_regulation::issue_seize_auth<test::coin_a::COIN_A>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::coin_a::COIN_A>(Result(0), Input(3))

//# programmable --sender A --inputs object(0xcf) object(1,3) @C @A
//> 0: sui::coin_regulation::issue_seize_auth<test::coin_a::COIN_A>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::coin_a::COIN_A>(Result(0), Input(3))

//# advance-epoch

//# view-object 4,0

//# view-object 4,1

// The SeizeAuth<COIN_A> for B lifts B's freeze for COIN_A.
//# programmable --sender A --inputs object(10,0) object(1,5) 1 @B
//> 0: SplitCoins(Input(1), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// It does not lift B's freeze for COIN_B.
//# programmable --sender A --inputs object(10,0) object(1,10) 1 @B
//> 0: SplitCoins(Input(1), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// It does not let A use B's COIN_B coin.
//# programmable --sender A --inputs object(4,1) object(10,0) 1 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// A coin seize and an address balance seize from B in one transaction.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::coin_a::COIN_A>>(10,@B,object(10,0)) object(10,0) object(4,0) 10 @A
//> 0: sui::balance::redeem_funds<test::coin_a::COIN_A>(Input(0));
//> 1: sui::balance::send_funds<test::coin_a::COIN_A>(Result(0), Input(4));
//> 2: SplitCoins(Input(2), [Input(3)]);
//> TransferObjects([Result(2)], Input(4))

// Address balance seizes from B and from C in one transaction.
//# programmable --sender A --inputs seize<sui::balance::Balance<test::coin_a::COIN_A>>(10,@B,object(10,0)) seize<sui::balance::Balance<test::coin_a::COIN_A>>(10,@C,object(11,0)) object(10,0) object(11,0) @A
//> 0: sui::balance::redeem_funds<test::coin_a::COIN_A>(Input(0));
//> 1: sui::balance::send_funds<test::coin_a::COIN_A>(Result(0), Input(4));
//> 2: sui::balance::redeem_funds<test::coin_a::COIN_A>(Input(1));
//> sui::balance::send_funds<test::coin_a::COIN_A>(Result(2), Input(4))

//# view-object 4,0

// A SeizeAuth<COIN_B> for B, issued after the freeze epoch.
//# programmable --sender A --inputs object(0xcf) object(1,8) @B @A
//> 0: sui::coin_regulation::issue_seize_auth<test::coin_b::COIN_B>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<test::coin_b::COIN_B>(Result(0), Input(3))

// Denied: a transaction may name one SeizeAuth per frozen address, even for different types.
//# programmable --sender A --inputs object(10,0) object(21,0) object(4,0) object(4,1) 1 @A
//> 0: SplitCoins(Input(2), [Input(4)]);
//> 1: SplitCoins(Input(3), [Input(4)]);
//> TransferObjects([Result(0), Result(1)], Input(5))

// B's COIN_B is seized in its own transaction.
//# programmable --sender A --inputs object(21,0) object(4,1) 1 @A
//> 0: SplitCoins(Input(1), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))
