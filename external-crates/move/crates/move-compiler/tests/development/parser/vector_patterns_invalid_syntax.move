// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

module 0x42::vector_patterns_invalid_syntax;

fun bare_syntax(v: vector<u64>): u64 {
    match (v) {
        [] => 0,
        _ => 1,
    }
}

fun multiple_spreads(v: vector<u64>): u64 {
    match (v) {
        vector[x, ...left, ...right] => x,
        _ => 0,
    }
}

fun spread_pattern(v: vector<u64>): u64 {
    match (v) {
        vector[x, ...1, y] => x + y,
        _ => 0,
    }
}

fun nested_rest_pattern(v: vector<u64>): u64 {
    match (v) {
        vector[5, ...vector[6, 7]] => 0,
        _ => 1,
    }
}

fun two_dot_rest(v: vector<u64>): u64 {
    match (v) {
        vector[x, ..rest] => x,
        _ => 0,
    }
}

fun too_many_type_arguments(v: vector<u64>): u64 {
    match (v) {
        vector<u64, u8>[x, ...] => x,
        _ => 0,
    }
}

fun invalid_rest_before_arrow(v: vector<u64>): u64 {
    match (v) {
        vector[x, ...1 => x,
        _ => 0,
    }
}

fun invalid_rest_before_or(v: vector<u64>): u64 {
    match (v) {
        vector[...1 | vector[] => 0,
        _ => 1,
    }
}
