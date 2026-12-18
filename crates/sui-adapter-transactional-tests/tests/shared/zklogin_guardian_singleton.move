// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//# init --accounts A B

//# programmable --sender A --inputs mutshared(0x5)
//> sui_system::sui_system::create_zklogin_guardian_state(Input(0));

//# programmable --sender B --inputs mutshared(0x5)
//> sui_system::sui_system::create_zklogin_guardian_state(Input(0));

//# view-object 1,2

//# view-object 1,1
