// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::hash::HashFunction;
use fastcrypto::traits::ToFromBytes;
use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
use sui_types::base_types::AuthorityName;
use sui_types::crypto::DefaultHash;

/// Derives a validator's ML-DSA-65 key pair from its name, until validator metadata contains an
/// ML-DSA public key.
///
/// The private key is not secret, because anyone can derive it. This module must only be compiled
/// under `cfg(msim)`.
pub fn derive_temporary_mldsa_key_pair(name: &AuthorityName) -> MLDSA65KeyPair {
    MLDSA65KeyPair::from_bytes(&DefaultHash::digest(name).digest)
        .expect("the digest length equals the ML-DSA-65 seed length")
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastcrypto::traits::{KeyPair, VerifyingKey};
    use sui_types::crypto::AuthorityPublicKey;

    #[test]
    fn derived_key_depends_on_name() {
        let derive = |byte| {
            derive_temporary_mldsa_key_pair(&AuthorityName::new([byte; AuthorityPublicKey::LENGTH]))
                .public()
                .clone()
        };

        assert_eq!(derive(1), derive(1));
        assert_ne!(derive(1), derive(2));
    }
}
