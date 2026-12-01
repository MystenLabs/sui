// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

module 0x42::vector_patterns_invalid;

public struct Resource { value: u64 }

fun redundant(v: vector<u64>): u64 {
    match (v) {
        vector[] => 0,
        vector[x, ..._] => x,
    }
}

fun borrowed_redundant(v: &vector<u64>): u64 {
    match (v) {
        vector[..._] => 0,
    }
}

fun mutable_redundant(v: &mut vector<u64>): u64 {
    match (v) {
        vector[..._] => 0,
    }
}

fun implicit_at_copy(v: vector<u64>): u64 {
    match (v) {
        all @ vector[x, ...rest] => all.length() + x + rest.length(),
        vector[] => 0,
    }
}

fun incomplete(v: vector<u64>): u64 {
    match (v) {
        vector[] => 0,
        vector[_] => 1,
    }
}

fun suffix_incomplete(v: vector<u64>): u64 {
    match (v) {
        vector[] => 0,
        vector[..., 0] => 1,
    }
}

fun middle_incomplete(v: vector<u64>): u64 {
    match (v) {
        vector[0, ..., 1] => 0,
        vector[] => 1,
    }
}

fun wrong_subject(v: u64): u64 {
    match (v) {
        vector[...] => 0,
    }
}

fun wrong_element(v: vector<bool>): u64 {
    match (v) {
        vector[0, ...] => 0,
        vector[...] => 1,
    }
}

fun borrowed_rest(v: &vector<u64>): u64 {
    match (v) {
        vector[...rest, _] => rest.length(),
        vector[] => 0,
    }
}

fun unused_borrowed_rest(v: &vector<u64>): u64 {
    match (v) {
        vector[..._rest] => 1,
    }
}

fun mutable_rest(v: &mut vector<u64>): u64 {
    match (v) {
        vector[_, ...rest] => rest.length(),
        vector[] => 0,
    }
}

fun guarded_rest(v: vector<u64>): u64 {
    match (v) {
        vector[_, ...rest, _] if (rest.is_empty()) => 1,
        _ => 0,
    }
}

fun discard_resource_suffix(v: vector<Resource>) {
    match (v) {
        vector[x, ...] => { let Resource { value: _ } = x; },
        vector[] => (),
    }
}

fun discard_resource_element(v: vector<Resource>) {
    match (v) {
        vector[_, ...rest] => { rest.destroy_empty(); },
        vector[] => (),
    }
}

fun implicit_at_copy_resource(v: vector<Resource>): u64 {
    match (v) {
        all @ vector[Resource { value }] => {
            all.destroy_empty();
            value
        },
        vector[] => 0,
    }
}

fun explicit_type_mismatch(v: vector<u64>): u64 {
    match (v) {
        vector<u8>[x, ...] => (x as u64),
        vector[...] => 0,
    }
}
