// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

/// This module verifies ML-DSA signatures as specified in FIPS 204
/// (https://nvlpubs.nist.gov/nistpubs/FIPS/NIST.FIPS.204.pdf).
/// It is only available on devnet and testnet.
module sui::mldsa;

#[allow(unused_const)]
const ENotSupported: u64 = 0; // Operation is not supported by the network.

/// - `signature`: The 3309-byte ML-DSA-65 signature, encoded as in FIPS 204.
/// - `public_key`: The 1952-byte ML-DSA-65 public key, encoded as in FIPS 204.
/// - `msg`: The message that we test the signature against.
///
/// If the signature is a valid ML-DSA-65 signature of the message and public key, return true.
/// Otherwise, return false. This is pure ML-DSA verification (FIPS 204 Algorithm 3, ML-DSA.Verify)
/// with an empty context string.
///
/// A Sui ML-DSA-65 account signature is serialized as
/// `0x07 || signature (3309 bytes) || public_key (1952 bytes)`, so split it before calling this.
/// It signs `blake2b256(intent || bcs(value))`, not the raw value, so pass that digest as `msg`;
/// for a personal message, `intent` is `x"030000"`.
/// The account's address is `blake2b256(0x07 || public_key)`. Check that it is the address you
/// expect, since anyone can make a valid signature with a key of their own.
///
/// ML-DSA signing is randomized by default, so a signer can produce many valid signatures for the
/// same key and message. Do not use signature bytes as an identifier or a replay key.
///
/// Aborts with `ENotSupported` if ML-DSA-65 verification is not enabled on the network.
public native fun mldsa65_verify(
    signature: &vector<u8>,
    public_key: &vector<u8>,
    msg: &vector<u8>,
): bool;
