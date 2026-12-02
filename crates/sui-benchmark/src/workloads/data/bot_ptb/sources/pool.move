// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

module bot_ptb::pool;

const EAbort: u64 = 1;

public struct Pool has key {
    id: UID,
    value: u64,
}

public struct Config has key {
    id: UID,
    value: u64,
}

public fun create_pools(n: u64, ctx: &mut TxContext) {
    n.do!(|i| transfer::share_object(Pool { id: object::new(ctx), value: i }));
}

public fun create_configs(n: u64, ctx: &mut TxContext) {
    n.do!(|i| transfer::share_object(Config { id: object::new(ctx), value: i }));
}

#[allow(unused_type_parameter)]
public fun touch0(pool: &mut Pool, x: u64) {
    pool.value = pool.value ^ x;
}

#[allow(unused_type_parameter)]
public fun touch_v0(pool: &mut Pool, x: vector<u8>) {
    pool.value = pool.value ^ x.length();
}

#[allow(unused_type_parameter)]
public fun read0(config: &Config, x: u64): u64 {
    config.value ^ x
}

#[allow(unused_type_parameter)]
public fun read_v0(config: &Config, x: vector<u8>): u64 {
    config.value ^ x.length()
}

#[allow(unused_type_parameter)]
public fun finish0(should_abort: bool) {
    assert!(!should_abort, EAbort);
}

#[allow(unused_type_parameter)]
public fun touch1<T0>(pool: &mut Pool, x: u64) {
    pool.value = pool.value ^ x;
}

#[allow(unused_type_parameter)]
public fun touch_v1<T0>(pool: &mut Pool, x: vector<u8>) {
    pool.value = pool.value ^ x.length();
}

#[allow(unused_type_parameter)]
public fun read1<T0>(config: &Config, x: u64): u64 {
    config.value ^ x
}

#[allow(unused_type_parameter)]
public fun read_v1<T0>(config: &Config, x: vector<u8>): u64 {
    config.value ^ x.length()
}

#[allow(unused_type_parameter)]
public fun finish1<T0>(should_abort: bool) {
    assert!(!should_abort, EAbort);
}

#[allow(unused_type_parameter)]
public fun touch2<T0, T1>(pool: &mut Pool, x: u64) {
    pool.value = pool.value ^ x;
}

#[allow(unused_type_parameter)]
public fun touch_v2<T0, T1>(pool: &mut Pool, x: vector<u8>) {
    pool.value = pool.value ^ x.length();
}

#[allow(unused_type_parameter)]
public fun read2<T0, T1>(config: &Config, x: u64): u64 {
    config.value ^ x
}

#[allow(unused_type_parameter)]
public fun read_v2<T0, T1>(config: &Config, x: vector<u8>): u64 {
    config.value ^ x.length()
}

#[allow(unused_type_parameter)]
public fun finish2<T0, T1>(should_abort: bool) {
    assert!(!should_abort, EAbort);
}

#[allow(unused_type_parameter)]
public fun touch3<T0, T1, T2>(pool: &mut Pool, x: u64) {
    pool.value = pool.value ^ x;
}

#[allow(unused_type_parameter)]
public fun touch_v3<T0, T1, T2>(pool: &mut Pool, x: vector<u8>) {
    pool.value = pool.value ^ x.length();
}

#[allow(unused_type_parameter)]
public fun read3<T0, T1, T2>(config: &Config, x: u64): u64 {
    config.value ^ x
}

#[allow(unused_type_parameter)]
public fun read_v3<T0, T1, T2>(config: &Config, x: vector<u8>): u64 {
    config.value ^ x.length()
}

#[allow(unused_type_parameter)]
public fun finish3<T0, T1, T2>(should_abort: bool) {
    assert!(!should_abort, EAbort);
}

#[allow(unused_type_parameter)]
public fun touch4<T0, T1, T2, T3>(pool: &mut Pool, x: u64) {
    pool.value = pool.value ^ x;
}

#[allow(unused_type_parameter)]
public fun touch_v4<T0, T1, T2, T3>(pool: &mut Pool, x: vector<u8>) {
    pool.value = pool.value ^ x.length();
}

#[allow(unused_type_parameter)]
public fun read4<T0, T1, T2, T3>(config: &Config, x: u64): u64 {
    config.value ^ x
}

#[allow(unused_type_parameter)]
public fun read_v4<T0, T1, T2, T3>(config: &Config, x: vector<u8>): u64 {
    config.value ^ x.length()
}

#[allow(unused_type_parameter)]
public fun finish4<T0, T1, T2, T3>(should_abort: bool) {
    assert!(!should_abort, EAbort);
}

#[allow(unused_type_parameter)]
public fun touch5<T0, T1, T2, T3, T4>(pool: &mut Pool, x: u64) {
    pool.value = pool.value ^ x;
}

#[allow(unused_type_parameter)]
public fun touch_v5<T0, T1, T2, T3, T4>(pool: &mut Pool, x: vector<u8>) {
    pool.value = pool.value ^ x.length();
}

#[allow(unused_type_parameter)]
public fun read5<T0, T1, T2, T3, T4>(config: &Config, x: u64): u64 {
    config.value ^ x
}

#[allow(unused_type_parameter)]
public fun read_v5<T0, T1, T2, T3, T4>(config: &Config, x: vector<u8>): u64 {
    config.value ^ x.length()
}

#[allow(unused_type_parameter)]
public fun finish5<T0, T1, T2, T3, T4>(should_abort: bool) {
    assert!(!should_abort, EAbort);
}

#[allow(unused_type_parameter)]
public fun touch6<T0, T1, T2, T3, T4, T5>(pool: &mut Pool, x: u64) {
    pool.value = pool.value ^ x;
}

#[allow(unused_type_parameter)]
public fun touch_v6<T0, T1, T2, T3, T4, T5>(pool: &mut Pool, x: vector<u8>) {
    pool.value = pool.value ^ x.length();
}

#[allow(unused_type_parameter)]
public fun read6<T0, T1, T2, T3, T4, T5>(config: &Config, x: u64): u64 {
    config.value ^ x
}

#[allow(unused_type_parameter)]
public fun read_v6<T0, T1, T2, T3, T4, T5>(config: &Config, x: vector<u8>): u64 {
    config.value ^ x.length()
}

#[allow(unused_type_parameter)]
public fun finish6<T0, T1, T2, T3, T4, T5>(should_abort: bool) {
    assert!(!should_abort, EAbort);
}
