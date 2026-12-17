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

#[test]
fun dummy_is_unique() {
    let first = tx_context::dummy();
    let mut digests = vector[*first.digest()];
    // The first call uses the fixed dummy hash, and every later call must generate a new one
    10u64.do!(|_| {
        let ctx = tx_context::dummy();
        assert!(!digests.contains(ctx.digest()));
        digests.push_back(*ctx.digest());
    });
}

// The hash generated from `tx_hash` with `counter`, which starts at the number of hashes in the test
fun generated_hash(mut tx_hash: vector<u8>, counter: u64): vector<u8> {
    tx_hash.append(std::bcs::to_bytes(&counter));
    sui::hash::blake2b256(&tx_hash)
}

#[test]
fun dummy_skips_predicted_hash() {
    let dummy_hash = *tx_context::dummy().digest();
    // With this hash there are two in the test, so it is what the next call to `dummy` generates
    let predicted = generated_hash(dummy_hash, 2);
    let ctx = tx_context::new(@0x1, predicted, 0, 0, 0);
    assert!(*ctx.digest() == predicted);
    // `dummy` skips the used hash instead of aborting
    let ctx = tx_context::dummy();
    assert!(*ctx.digest() == generated_hash(dummy_hash, 3));
}

#[test, expected_failure(abort_code = tx_context::ENoIDsCreated)]
fun last_created_object_id_without_ids() {
    tx_context::dummy().last_created_object_id();
}

#[test]
fun dummy_tx_hash_with_hint_bytes() {
    assert!(
        tx_context::dummy_tx_hash_with_hint(0x0102030405060708) ==
        x"0807060504030201000000000000000000000000000000000000000000000000",
    );
}

#[test]
fun new_from_hint_is_unique() {
    let hint_hash = tx_context::dummy_tx_hash_with_hint(7);
    let ctx1 = tx_context::new_from_hint(@0x1, 7, 0, 0, 0);
    assert!(ctx1.digest() == &hint_hash);
    let ctx2 = tx_context::new_from_hint(@0x1, 7, 0, 0, 0);
    assert!(ctx2.digest() != &hint_hash);
    assert!(tx_context::dummy_tx_hash_with_hint(7) == hint_hash);
}

#[test, expected_failure(abort_code = tx_context::EDuplicateTxHash)]
fun new_duplicate_tx_hash() {
    let _ctx1 = tx_context::new(@0x1, HASH1, 0, 0, 0);
    let _ctx2 = tx_context::new(@0x2, HASH1, 0, 0, 0);
}

#[test, expected_failure(abort_code = tx_context::EDuplicateTxHash)]
fun new_from_hint_duplicate_tx_hash() {
    let _ctx1 = tx_context::new_from_hint(@0x1, 7, 0, 0, 0);
    // Aborts since `new_from_hint` used this hash
    let _ctx2 = tx_context::new(@0x1, tx_context::dummy_tx_hash_with_hint(7), 0, 0, 0);
}

#[test]
fun unique_tx_hash_with_hint_is_unique() {
    // The hashes differ even though no `TxContext` has used the first one
    let hash1 = tx_context::unique_tx_hash_with_hint(7);
    let hash2 = tx_context::unique_tx_hash_with_hint(7);
    assert!(hash1 == tx_context::dummy_tx_hash_with_hint(7));
    assert!(hash1 != hash2);

    // Other functions do not take the returned hashes
    let ctx = tx_context::new_from_hint(@0x1, 7, 0, 0, 0);
    assert!(ctx.digest() != &hash1);
    assert!(ctx.digest() != &hash2);

    let ctx = tx_context::new(@0x1, hash1, 0, 0, 0);
    assert!(ctx.digest() == &hash1);
    let ctx = tx_context::new(@0x1, hash2, 0, 0, 0);
    assert!(ctx.digest() == &hash2);
}

#[test, expected_failure(abort_code = tx_context::EDuplicateTxHash)]
fun unique_tx_hash_with_hint_duplicate_tx_hash() {
    let hash = tx_context::unique_tx_hash_with_hint(7);
    let _ctx1 = tx_context::new(@0x1, hash, 0, 0, 0);
    let _ctx2 = tx_context::new(@0x1, hash, 0, 0, 0);
}

#[test]
fun token_test_ctx_digests_are_unique() {
    let dummy_hash = x"3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532";
    let ctx1 = sui::token_test_utils::ctx(@0xA);
    let digest1 = *ctx1.digest();
    assert!(digest1 == dummy_hash);
    let ctx2 = sui::token_test_utils::ctx(@0xB);
    let digest2 = *ctx2.digest();
    let ctx3 = tx_context::dummy();
    let digest3 = *ctx3.digest();
    let ctx4 = sui::token_test_utils::ctx(@0xC);
    let digest4 = *ctx4.digest();
    assert!(digest2 != digest1);
    assert!(digest3 != digest1 && digest3 != digest2);
    assert!(digest4 != digest1 && digest4 != digest2 && digest4 != digest3);
}
