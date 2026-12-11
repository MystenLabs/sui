// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Seizing a coin type with a type argument from an upgraded package.
// The freeze and the SeizeAuth name the type as V2::m::One<V3::m::New>.
// Named by its defining IDs it is V1::m::One<V2::m::New>.
// Object 4,1 is the ComplianceCap, 4,4 is B's Coin, and 7,0 is the SeizeAuth.

//# init --accounts A B C --addresses V1=0x0 V2=0x0 V3=0x0

//# publish --upgradeable --sender A
#[allow(unused)]
module V1::m {
    public struct One<phantom A> has key { id: UID }
}

//# upgrade --package V1 --upgrade-capability 1,1 --sender A
#[allow(unused)]
module V2::m {
    public struct One<phantom A> has key { id: UID }

    // First defined in version 2.
    public struct New has key { id: UID }
}

//# upgrade --package V2 --upgrade-capability 1,1 --sender A
#[allow(unused)]
module V3::m {
    use sui::coin_registry::{Self, CoinRegistry};

    public struct One<phantom A> has key { id: UID }

    public struct New has key { id: UID }

    // Fresh IDs in order: TreasuryCap, ComplianceCap, MetadataCap, A's Coin, B's Coin.
    public fun create_one<A>(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (mut currency, mut treasury_cap) = coin_registry::new_currency<One<A>>(
            registry,
            9,
            b"UP".to_string(),
            b"Upgrade".to_string(),
            b"".to_string(),
            b"".to_string(),
            ctx,
        );
        let cap = currency.make_compliance_regulated(true, ctx);
        let metadata_cap = currency.finalize(ctx);
        let mut coin = treasury_cap.mint(10000, ctx);
        transfer::public_transfer(coin.split(100, ctx), b);
        coin.split(100, ctx).send_funds(b);
        transfer::public_transfer(coin, ctx.sender());
        transfer::public_transfer(cap, ctx.sender());
        transfer::public_transfer(metadata_cap, ctx.sender());
        transfer::public_freeze_object(treasury_cap);
    }
}

//# run V3::m::create_one --type-args V3::m::New --args object(0xc) @B --sender A

//# create-checkpoint

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(4,1) @B --type-args V2::m::One<V3::m::New> --sender A

//# programmable --sender A --inputs object(0xcf) object(4,1) @B @A
//> 0: sui::coin_regulation::issue_seize_auth<V2::m::One<V3::m::New>>(Input(0), Input(1), Input(2));
//> sui::coin_regulation::transfer_seize_auth<V2::m::One<V3::m::New>>(Result(0), Input(3))

//# advance-epoch

// Rejected: address balances are keyed by defining IDs, so this names an empty balance.
//# programmable --sender A --inputs seize<sui::balance::Balance<V2::m::One<V3::m::New>>>(40,@B,object(7,0)) object(7,0) @A
//> 0: sui::balance::redeem_funds<V2::m::One<V3::m::New>>(Input(0));
//> 1: sui::balance::send_funds<V2::m::One<V3::m::New>>(Result(0), Input(2));

// Address balance seize, with the type named by its defining IDs.
//# programmable --sender A --inputs seize<sui::balance::Balance<V1::m::One<V2::m::New>>>(40,@B,object(7,0)) object(7,0) @A
//> 0: sui::balance::redeem_funds<V1::m::One<V2::m::New>>(Input(0));
//> 1: sui::balance::send_funds<V1::m::One<V2::m::New>>(Result(0), Input(2));

// Coin seize.
//# programmable --sender A --inputs object(4,4) object(7,0) 40 @A
//> 0: SplitCoins(Input(0), [Input(2)]);
//> TransferObjects([Result(0)], Input(3))

// Unfreezing waits for an epoch after the SeizeAuth destroy, so this aborts.
//# programmable --sender A --inputs object(0xcf) object(4,1) object(7,0) @B object(4,4) @A
//> 0: sui::coin_regulation::destroy_seize_auth<V2::m::One<V3::m::New>>(Input(0), Input(2));
//> 1: sui::coin_regulation::unfreeze_address<V2::m::One<V3::m::New>>(Input(0), Input(1), Input(3));
//> TransferObjects([Input(4)], Input(5))

//# run sui::coin_regulation::destroy_seize_auth --args object(0xcf) object(7,0) --type-args V2::m::One<V3::m::New> --sender A

//# advance-epoch

//# run sui::coin_regulation::unfreeze_address --args object(0xcf) object(4,1) @B --type-args V2::m::One<V3::m::New> --sender A

// Once unfrozen, B can move the coin.
//# programmable --sender B --inputs object(4,4) @A
//> TransferObjects([Input(0)], Input(1))

//# view-object 4,4
