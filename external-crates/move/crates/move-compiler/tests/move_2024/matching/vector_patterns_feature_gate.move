// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

module 0x42::vector_patterns_feature_gate;

fun gated(v: vector<u64>): u64 {
    match (v) {
        vector[] => 0,
        vector[x, ...] => x,
    }
}
