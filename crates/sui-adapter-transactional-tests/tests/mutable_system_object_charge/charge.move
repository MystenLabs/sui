// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// A mutable FreezeList input owes the 250_000_000 MIST pre-execution charge. Signing rejects a
// budget below that charge plus the minimum budget of 1_000_000 MIST. A budget equal to the sum
// passes signing, but leaves no room for computation: it runs out of gas and consumes the whole
// budget. A larger budget executes successfully.

//# init --accounts A --addresses test=0x0

//# publish --sender A
module test::m;

use sui::coin_regulation::FreezeList;

public fun touch(_freeze_list: &mut FreezeList) {}

//# view-object 0,0

// Below the charge plus the minimum budget: rejected at signing, nothing is charged.
//# programmable --sender A --inputs mutshared(0xcf) --gas-budget 250999999
//> test::m::touch(Input(0));

//# view-object 0,0

// Equal to the charge plus the minimum budget: runs out of gas, the whole budget is charged.
//# programmable --sender A --inputs mutshared(0xcf) --gas-budget 251000000
//> test::m::touch(Input(0));

//# view-object 0,0

// The additional budget covers normal input and execution gas after the pre-execution charge.
//# programmable --sender A --inputs mutshared(0xcf) --gas-budget 500000000
//> test::m::touch(Input(0));

//# view-object 0,0
