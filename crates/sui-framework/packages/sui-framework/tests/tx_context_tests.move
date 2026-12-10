// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

#[test_only]
module sui::tx_context_tests;

#[test]
fun test_id_generation() {
    let mut ctx = tx_context::dummy();
    assert!(ctx.get_ids_created() == 0);

    let id1 = object::new(&mut ctx);
    let id2 = object::new(&mut ctx);

    // new_id should always produce fresh ID's
    assert!(&id1 != &id2);
    assert!(ctx.get_ids_created() == 2);
    id1.delete();
    id2.delete();
}

const HASH1: vector<u8> = x"0101010101010101010101010101010101010101010101010101010101010101";
const HASH2: vector<u8> = x"0202020202020202020202020202020202020202020202020202020202020202";

#[test]
fun digest_is_of_active_context() {
    let ctx1 = tx_context::new(@0x1, HASH1, 0, 0, 0);
    let digest1 = ctx1.digest();
    assert!(*digest1 == HASH1);
    assert!(ctx1.digest() == digest1);

    let ctx2 = tx_context::new(@0x2, HASH2, 0, 0, 0);
    assert!(*ctx2.digest() == HASH2);
    assert!(*ctx1.digest() == HASH2);
    // A reference borrowed before the new context keeps its value
    assert!(*digest1 == HASH1);
}

#[test]
fun increment_epoch_preserves_active_digest() {
    let mut ctx1 = tx_context::new(@0x1, HASH1, 0, 0, 0);
    let ctx2 = tx_context::new(@0x2, HASH2, 0, 0, 0);
    ctx1.increment_epoch_number();
    ctx1.increment_epoch_timestamp(1);
    assert!(*ctx1.digest() == HASH2);
    assert!(*ctx2.digest() == HASH2);
    assert!(ctx2.epoch() == 1);
    assert!(ctx2.epoch_timestamp_ms() == 1);
}

#[test]
fun bcs_bytes_are_zero() {
    let ctx = tx_context::new(@0x1, HASH1, 1, 1, 1);
    let bytes = std::bcs::to_bytes(&ctx);
    assert!(bytes.length() == 57);
    assert!(bytes.all!(|b| *b == 0));
}
