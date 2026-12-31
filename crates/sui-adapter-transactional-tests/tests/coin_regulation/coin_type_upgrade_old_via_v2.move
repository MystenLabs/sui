// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// A coin type from version 1, named through the version 2 package ID.
// Later transactions name the coin type as V2::m::Old.
// Named by its defining IDs it is V1::m::Old.
// The freeze and the pause resolve the name to the defining IDs, and signing and execution match
// it there. A withdrawal must name the defining IDs. B is frozen, then the coin is paused.

//# init --accounts A B C --addresses V1=0x0 V2=0x0 V3=0x0

//# publish --upgradeable --sender A
#[allow(unused)]
module V1::m {
    public struct Old has key { id: UID }
}

//# upgrade --package V1 --upgrade-capability 1,1 --sender A
#[allow(unused)]
module V2::m {
    public struct Old has key { id: UID }
}

//# upgrade --package V2 --upgrade-capability 1,1 --sender A
#[allow(unused)]
module V3::m {
    use sui::coin::TreasuryCap;
    use sui::coin_registry::{Self, CoinRegistry};

    public struct Old has key { id: UID }

    // Fresh IDs in order: TreasuryCap, ComplianceCap, MetadataCap, A's Coin, B's Coin.
    public fun create_old(registry: &mut CoinRegistry, b: address, ctx: &mut TxContext) {
        let (mut currency, mut treasury_cap) = coin_registry::new_currency<Old>(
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
        transfer::public_transfer(treasury_cap, ctx.sender());
    }

    public fun mint_funds<T>(cap: &mut TreasuryCap<T>, amount: u64, recipient: address) {
        cap.mint_balance(amount).send_funds(recipient);
    }
}

//# run V3::m::create_old --args object(0xc) @B --sender A

//# create-checkpoint

//# run sui::coin_regulation::freeze_address --args object(0xcf) object(4,1) @B --type-args V2::m::Old --sender A

// Frozen sender: Coin.
//# programmable --sender B --inputs object(4,4) 1 @A
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))

// Frozen sender: address balance named through V2. Balances are keyed by defining IDs, so
// this names an empty balance and the funds check rejects it.
//# programmable --sender B --inputs withdraw<sui::balance::Balance<V2::m::Old>>(1) @A
//> 0: sui::balance::redeem_funds<V2::m::Old>(Input(0));
//> 1: sui::balance::send_funds<V2::m::Old>(Result(0), Input(1));

// Frozen sender: address balance, with the type named by its defining IDs.
//# programmable --sender B --inputs withdraw<sui::balance::Balance<V1::m::Old>>(1) @A
//> 0: sui::balance::redeem_funds<V1::m::Old>(Input(0));
//> 1: sui::balance::send_funds<V1::m::Old>(Result(0), Input(1));

// Frozen recipient: funds minted with the type named through V2. Only the deposit names the
// coin type, and execution reads it as a runtime type.
//# run V3::m::mint_funds --args object(4,0) 1 @B --type-args V2::m::Old --sender A

//# run sui::coin_regulation::enable_global_pause --args object(0xcf) object(4,1) --type-args V2::m::Old --sender A

// Paused: Coin input, no frozen address involved.
//# programmable --sender A --inputs object(4,3) 1 @C
//> 0: SplitCoins(Input(0), [Input(1)]);
//> TransferObjects([Result(0)], Input(2))
