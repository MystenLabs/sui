// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use fastcrypto_zkp::bn254::zk_login::JwkId;
use fastcrypto_zkp::bn254::zk_login::{JWK, OIDCProvider};
use fastcrypto_zkp::bn254::zk_login_api::ZkLoginEnv;
use imbl::hashmap::HashMap as ImHashMap;
use itertools::Itertools as _;
use mysten_common::debug_fatal;
use nonempty::NonEmpty;
use parking_lot::RwLock;
use prometheus::{IntCounter, Registry, register_int_counter_with_registry};
use shared_crypto::intent::Intent;
use std::str::FromStr;
use std::sync::Arc;
use sui_protocol_config::Chain;
use sui_protocol_config::ProtocolConfig;
use sui_types::address_alias;
use sui_types::address_alias::AddressAliases;
use sui_types::base_types::{SequenceNumber, SuiAddress};
use sui_types::digests::SenderSignedDataDigest;
use sui_types::digests::ZKLoginInputsDigest;
use sui_types::signature_verification::{
    VerifiedDigestCache, verify_sender_signed_data_message_signatures,
};
use sui_types::storage::ObjectStore;
use sui_types::transaction::{SenderSignedData, TransactionDataAPI};
use sui_types::{
    committee::Committee,
    crypto::{AuthoritySignInfoTrait, VerificationObligation},
    error::{SuiErrorKind, SuiResult},
    message_envelope::Message,
    messages_checkpoint::SignedCheckpointSummary,
    signature::VerifyParams,
};
use tracing::debug;

/// Verifies signatures in ways that are faster than verifying each signature individually.
/// - BLS signatures (checkpoints) - batch verification.
/// - User signed data - caching.
pub struct SignatureVerifier {
    committee: Arc<Committee>,
    object_store: Arc<dyn ObjectStore + Send + Sync>,
    signed_data_cache: VerifiedDigestCache<SenderSignedDataDigest, Vec<u8>>,
    zklogin_inputs_cache: Arc<VerifiedDigestCache<ZKLoginInputsDigest>>,

    /// Map from JwkId (iss, kid) to the fetched JWK for that key.
    /// We use an immutable data structure because verification of ZKLogins may be slow, so we
    /// don't want to pass a reference to the map to the verify method, since that would lead to a
    /// lengthy critical section. Instead, we use an immutable data structure which can be cloned
    /// very cheaply.
    jwks: RwLock<ImHashMap<JwkId, JWK>>,

    /// The epoch's rules for user signatures, apart from its JWKs.
    params: SignatureVerificationParams,

    pub metrics: Arc<SignatureVerifierMetrics>,
}

/// The rules a validator verifies user signatures under in an epoch: the zkLogin providers
/// and environment it accepts, the schemes multisig may hold, and whether a signer may sign
/// through the aliases of its address. Only the epoch's active JWKs are missing to make them
/// [`VerifyParams`]. Every verifier that must agree with validators builds them here, from the
/// epoch's protocol config, so that a new protocol flag reaches all of them.
#[derive(Clone, Debug)]
pub struct SignatureVerificationParams {
    /// A list of supported OAuth providers for ZkLogin.
    supported_providers: Vec<OIDCProvider>,
    /// The environment (prod/test) the code runs in. It decides which verifying key to use in fastcrypto.
    zklogin_env: ZkLoginEnv,
    /// Flag to determine whether legacy address (derived from padded address seed) should be verified.
    verify_legacy_zklogin_address: bool,
    // Flag to determine whether zkLogin inside multisig is accepted.
    accept_zklogin_in_multisig: bool,
    // Flag to determine whether passkey inside multisig is accepted.
    accept_passkey_in_multisig: bool,
    /// Flag to determine whether ML-DSA-65 inside multisig is accepted; fed by
    /// the `mldsa65_auth` protocol flag, which covers standalone use as well.
    accept_mldsa65_in_multisig: bool,
    /// Flag to determine whether secp384r1 signatures are accepted.
    accept_secp384r1: bool,
    /// Value that sets the upper bound for max_epoch in zkLogin signature.
    zklogin_max_epoch_upper_bound_delta: Option<u64>,
    /// Flag to determine whether additional multisig checks are performed.
    additional_multisig_checks: bool,
    /// Flag to determine whether additional zkLogin public identifier structure is validated.
    validate_zklogin_public_identifier: bool,
    /// Flag to determine whether secp256r1 public keys in the SEC1 compact encoding are rejected.
    secp256r1_strict_public_keys: bool,
    /// Flag to determine whether a multisig whose signature count differs from its bitmap is
    /// rejected.
    strict_multisig_signature_count: bool,
    /// If true, uses address aliases during signature verification.
    enable_address_aliases: bool,
}

impl SignatureVerificationParams {
    /// The rules of an epoch that runs `protocol_config` on `chain`.
    pub fn new(protocol_config: &ProtocolConfig, chain: Chain) -> Self {
        let zklogin_env = match chain {
            // Testnet and mainnet are treated the same since it is permanent.
            Chain::Mainnet | Chain::Testnet => ZkLoginEnv::Prod,
            _ => ZkLoginEnv::Test,
        };
        let supported_providers = protocol_config
            .zklogin_supported_providers()
            .iter()
            .map(|s| OIDCProvider::from_str(s).expect("Invalid provider string"))
            .collect();
        Self {
            supported_providers,
            zklogin_env,
            verify_legacy_zklogin_address: protocol_config.verify_legacy_zklogin_address(),
            accept_zklogin_in_multisig: protocol_config.accept_zklogin_in_multisig(),
            accept_passkey_in_multisig: protocol_config.accept_passkey_in_multisig(),
            accept_mldsa65_in_multisig: protocol_config.mldsa65_auth(),
            accept_secp384r1: protocol_config.secp384r1_auth(),
            zklogin_max_epoch_upper_bound_delta: protocol_config
                .zklogin_max_epoch_upper_bound_delta(),
            additional_multisig_checks: protocol_config.additional_multisig_checks(),
            validate_zklogin_public_identifier: protocol_config
                .validate_zklogin_public_identifier(),
            secp256r1_strict_public_keys: protocol_config.secp256r1_strict_public_keys(),
            strict_multisig_signature_count: protocol_config.strict_multisig_signature_count(),
            enable_address_aliases: protocol_config.address_aliases(),
        }
    }

    /// Whether a signer may sign through the aliases of its address, which the signer's
    /// `AddressAliases` object lists.
    pub fn address_aliases_enabled(&self) -> bool {
        self.enable_address_aliases
    }

    /// These rules, with `jwks` as the active JWKs that zkLogin signatures verify against.
    pub fn verify_params(&self, jwks: ImHashMap<JwkId, JWK>) -> VerifyParams {
        VerifyParams::new(
            jwks,
            self.supported_providers.clone(),
            self.zklogin_env,
            self.verify_legacy_zklogin_address,
            self.accept_zklogin_in_multisig,
            self.accept_passkey_in_multisig,
            self.zklogin_max_epoch_upper_bound_delta,
            self.additional_multisig_checks,
            self.validate_zklogin_public_identifier,
        )
        .with_mldsa65_in_multisig(self.accept_mldsa65_in_multisig)
        .with_secp384r1(self.accept_secp384r1)
        .with_secp256r1_strict_public_keys(self.secp256r1_strict_public_keys)
        .with_strict_multisig_signature_count(self.strict_multisig_signature_count)
    }
}

/// The addresses whose signature may stand for `signer`'s: the ones its `AddressAliases` object
/// lists when it has one, and `signer` alone when it has none.
pub fn signer_alias_set(
    signer: SuiAddress,
    aliases: Option<&AddressAliases>,
) -> NonEmpty<SuiAddress> {
    let Some(aliases) = aliases else {
        return NonEmpty::singleton(signer);
    };
    NonEmpty::from_vec(aliases.aliases.contents.clone()).unwrap_or_else(|| {
        debug_fatal!(
            "AddressAliases struct has empty aliases field for signer {}",
            signer
        );
        NonEmpty::singleton(signer)
    })
}

impl SignatureVerifier {
    pub fn new(
        committee: Arc<Committee>,
        object_store: Arc<dyn ObjectStore + Send + Sync>,
        metrics: Arc<SignatureVerifierMetrics>,
        params: SignatureVerificationParams,
    ) -> Self {
        Self {
            committee,
            object_store,
            signed_data_cache: VerifiedDigestCache::new(
                metrics.signed_data_cache_hits.clone(),
                metrics.signed_data_cache_misses.clone(),
                metrics.signed_data_cache_evictions.clone(),
            ),
            zklogin_inputs_cache: Arc::new(VerifiedDigestCache::new(
                metrics.zklogin_inputs_cache_hits.clone(),
                metrics.zklogin_inputs_cache_misses.clone(),
                metrics.zklogin_inputs_cache_evictions.clone(),
            )),
            jwks: Default::default(),
            params,
            metrics,
        }
    }

    /// Insert a JWK into the verifier state. Pre-existing entries for a given JwkId will not be
    /// overwritten.
    pub(crate) fn insert_jwk(&self, jwk_id: &JwkId, jwk: &JWK) {
        let mut jwks = self.jwks.write();
        match jwks.entry(jwk_id.clone()) {
            imbl::hashmap::Entry::Occupied(_) => {
                debug!("JWK with kid {:?} already exists", jwk_id);
            }
            imbl::hashmap::Entry::Vacant(entry) => {
                debug!("inserting JWK with kid: {:?}", jwk_id);
                entry.insert(jwk.clone());
            }
        }
    }

    pub fn has_jwk(&self, jwk_id: &JwkId, jwk: &JWK) -> bool {
        let jwks = self.jwks.read();
        jwks.get(jwk_id) == Some(jwk)
    }

    pub fn get_jwks(&self) -> ImHashMap<JwkId, JWK> {
        self.jwks.read().clone()
    }

    // For each required signer in the transaction, returns the signature index and
    // version of the AddressAliases object used to verify it.
    pub fn verify_tx_with_current_aliases(
        &self,
        signed_tx: &SenderSignedData,
    ) -> SuiResult<NonEmpty<(u8, Option<SequenceNumber>)>> {
        let mut alias_versions_by_signer = Vec::new();
        let mut aliases = Vec::new();

        // Look up aliases for each address at the current version.
        let signers = signed_tx.intent_message().value.required_signers();
        for signer in signers {
            if !self.params.address_aliases_enabled() {
                alias_versions_by_signer.push((signer, None));
                aliases.push((signer, NonEmpty::singleton(signer)));
            } else {
                // Look up aliases for the signer using the derived object address.
                let address_aliases =
                    address_alias::get_address_aliases_from_store(&self.object_store, signer)?;

                alias_versions_by_signer.push((signer, address_aliases.as_ref().map(|(_, v)| *v)));
                aliases.push((
                    signer,
                    signer_alias_set(signer, address_aliases.as_ref().map(|(aliases, _)| aliases)),
                ));
            }
        }

        // Verify and get the signature indices for each required signer.
        let sig_indices = self.verify_tx(signed_tx, &alias_versions_by_signer, aliases)?;

        // Combine signature indices with alias versions.
        let result: Vec<(u8, Option<SequenceNumber>)> = sig_indices
            .into_iter()
            .zip_eq(alias_versions_by_signer.into_iter().map(|(_, seq)| seq))
            .collect();

        Ok(NonEmpty::from_vec(result).expect("must have at least one required_signer"))
    }

    pub fn verify_tx_require_no_aliases(&self, signed_tx: &SenderSignedData) -> SuiResult {
        let current_aliases = self.verify_tx_with_current_aliases(signed_tx)?;
        for (_, version) in current_aliases {
            if version.is_some() {
                return Err(SuiErrorKind::AliasesChanged.into());
            }
        }
        Ok(())
    }

    fn verify_tx(
        &self,
        signed_tx: &SenderSignedData,
        alias_versions: &Vec<(SuiAddress, Option<SequenceNumber>)>,
        aliased_addresses: Vec<(SuiAddress, NonEmpty<SuiAddress>)>,
    ) -> SuiResult<Vec<u8>> {
        let digest = signed_tx.full_message_digest_with_alias_versions(alias_versions);

        if let Some(indices) = self.signed_data_cache.get_cached(&digest) {
            return Ok(indices);
        }

        let verify_params = self.params.verify_params(self.jwks.read().clone());
        let indices = verify_sender_signed_data_message_signatures(
            signed_tx,
            self.committee.epoch(),
            &verify_params,
            self.zklogin_inputs_cache.clone(),
            aliased_addresses,
        )?;

        self.signed_data_cache
            .cache_with_value(digest, indices.clone());
        Ok(indices)
    }

    pub fn clear_signature_cache(&self) {
        self.signed_data_cache.clear();
        self.zklogin_inputs_cache.clear();
    }
}

pub struct SignatureVerifierMetrics {
    pub signed_data_cache_hits: IntCounter,
    pub signed_data_cache_misses: IntCounter,
    pub signed_data_cache_evictions: IntCounter,
    pub zklogin_inputs_cache_hits: IntCounter,
    pub zklogin_inputs_cache_misses: IntCounter,
    pub zklogin_inputs_cache_evictions: IntCounter,
}

impl SignatureVerifierMetrics {
    pub fn new(registry: &Registry) -> Arc<Self> {
        Arc::new(Self {
            signed_data_cache_hits: register_int_counter_with_registry!(
                "signed_data_cache_hits",
                "Number of signed data which were known to be verified because of signature cache.",
                registry
            )
            .unwrap(),
            signed_data_cache_misses: register_int_counter_with_registry!(
                "signed_data_cache_misses",
                "Number of signed data which missed the signature cache.",
                registry
            )
            .unwrap(),
            signed_data_cache_evictions: register_int_counter_with_registry!(
                "signed_data_cache_evictions",
                "Number of times we evict a pre-existing signed data were known to be verified because of signature cache.",
                registry
            )
                .unwrap(),
                zklogin_inputs_cache_hits: register_int_counter_with_registry!(
                    "zklogin_inputs_cache_hits",
                    "Number of zklogin signature which were known to be partially verified because of zklogin inputs cache.",
                    registry
                )
                .unwrap(),
                zklogin_inputs_cache_misses: register_int_counter_with_registry!(
                    "zklogin_inputs_cache_misses",
                    "Number of zklogin signatures which missed the zklogin inputs cache.",
                    registry
                )
                .unwrap(),
                zklogin_inputs_cache_evictions: register_int_counter_with_registry!(
                    "zklogin_inputs_cache_evictions",
                    "Number of times we evict a pre-existing zklogin inputs digest that was known to be verified because of zklogin inputs cache.",
                    registry
                )
                .unwrap(),
        })
    }
}

/// Batch-verifies checkpoint signatures - if any fail return error.
pub(crate) fn batch_verify_checkpoints(
    committee: &Committee,
    checkpoints: &[&SignedCheckpointSummary],
) -> SuiResult {
    for ckpt in checkpoints {
        ckpt.data().verify_epoch(committee.epoch())?;
    }

    let mut obligation = VerificationObligation::default();

    for ckpt in checkpoints {
        let idx = obligation.add_message(ckpt.data(), ckpt.epoch(), Intent::sui_app(ckpt.scope()));
        ckpt.auth_sig()
            .add_to_verification_obligation(committee, &mut obligation, idx)?;
    }

    obligation.verify_all()
}

#[cfg(test)]
mod tests {
    use sui_protocol_config::ProtocolVersion;
    use sui_types::base_types::ObjectID;
    use sui_types::collection_types::VecSet;
    use sui_types::id::UID;

    use super::*;

    /// Each rule follows its own protocol flag in every protocol version, so two flags enabled in
    /// different versions cannot trade places, and the chain alone decides the zkLogin environment.
    #[test]
    fn params_follow_the_protocol_config_and_chain() {
        let jwk_id = JwkId::new("https://accounts.google.com".to_owned(), "kid".to_owned());
        let jwk = JWK {
            kty: "RSA".to_owned(),
            e: "AQAB".to_owned(),
            n: "n".to_owned(),
            alg: "RS256".to_owned(),
        };
        let jwks: ImHashMap<JwkId, JWK> = [(jwk_id, jwk)].into_iter().collect();

        for (chain, zk_login_env) in [
            (Chain::Mainnet, ZkLoginEnv::Prod),
            (Chain::Testnet, ZkLoginEnv::Prod),
            (Chain::Unknown, ZkLoginEnv::Test),
        ] {
            for version in ProtocolVersion::MIN.as_u64()..=ProtocolVersion::MAX.as_u64() {
                let config = ProtocolConfig::get_for_version(version.into(), chain);
                let params = SignatureVerificationParams::new(&config, chain);
                let verify = params.verify_params(jwks.clone());
                let context = format!("{chain:?} version {version}");

                assert_eq!(verify.oidc_provider_jwks, jwks, "{context}");
                let providers: Vec<OIDCProvider> = config
                    .zklogin_supported_providers()
                    .iter()
                    .map(|s| OIDCProvider::from_str(s).unwrap())
                    .collect();
                assert_eq!(verify.supported_providers, providers, "{context}");
                assert_eq!(verify.zk_login_env, zk_login_env, "{context}");
                assert_eq!(
                    verify.verify_legacy_zklogin_address,
                    config.verify_legacy_zklogin_address(),
                    "{context}"
                );
                assert_eq!(
                    verify.accept_zklogin_in_multisig,
                    config.accept_zklogin_in_multisig(),
                    "{context}"
                );
                assert_eq!(
                    verify.accept_passkey_in_multisig,
                    config.accept_passkey_in_multisig(),
                    "{context}"
                );
                assert_eq!(
                    verify.accept_mldsa65_in_multisig,
                    config.mldsa65_auth(),
                    "{context}"
                );
                assert_eq!(
                    verify.accept_secp384r1,
                    config.secp384r1_auth(),
                    "{context}"
                );
                assert_eq!(
                    verify.strict_multisig_signature_count,
                    config.strict_multisig_signature_count(),
                    "{context}"
                );
                assert_eq!(
                    verify.zklogin_max_epoch_upper_bound_delta,
                    config.zklogin_max_epoch_upper_bound_delta(),
                    "{context}"
                );
                assert_eq!(
                    verify.additional_multisig_checks,
                    config.additional_multisig_checks(),
                    "{context}"
                );
                assert_eq!(
                    verify.validate_zklogin_public_identifier,
                    config.validate_zklogin_public_identifier(),
                    "{context}"
                );
                assert_eq!(
                    verify.secp256r1_strict_public_keys,
                    config.secp256r1_strict_public_keys(),
                    "{context}"
                );
                assert_eq!(
                    params.address_aliases_enabled(),
                    config.address_aliases(),
                    "{context}"
                );
            }
        }
    }

    /// A signer without an `AddressAliases` object signs only as itself, and a signer with one
    /// signs as any address it lists, which need not include the signer.
    #[test]
    fn aliases_replace_the_signer_only_when_it_has_them() {
        let signer = SuiAddress::random_for_testing_only();
        let alias = SuiAddress::random_for_testing_only();
        let aliases = AddressAliases {
            id: UID::new(ObjectID::random()),
            aliases: VecSet {
                contents: vec![alias],
            },
        };

        assert_eq!(signer_alias_set(signer, None), NonEmpty::singleton(signer));
        assert_eq!(
            signer_alias_set(signer, Some(&aliases)),
            NonEmpty::singleton(alias)
        );
    }
}
