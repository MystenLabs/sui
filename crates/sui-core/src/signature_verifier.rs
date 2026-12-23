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
use std::collections::BTreeSet;
use std::sync::Arc;
use sui_types::address_alias;
use sui_types::base_types::{SequenceNumber, SuiAddress};
use sui_types::digests::{SenderSignedDataDigest, ZKLoginInputsDigest, ZkLoginGuardianKeysDigest};
use sui_types::signature_verification::{
    VerifiedDigestCache, verify_sender_signed_data_message_signatures,
};
use sui_types::storage::ObjectStore;
use sui_types::transaction::{SenderSignedData, TransactionDataAPI};
use sui_types::zklogin_guardian::GuardianSnapshot;
use sui_types::{
    committee::Committee,
    crypto::{AuthoritySignInfoTrait, VerificationObligation},
    error::{SuiErrorKind, SuiResult},
    message_envelope::Message,
    messages_checkpoint::SignedCheckpointSummary,
    signature::VerifyParams,
};
use tracing::debug;

pub struct VerifiedSignatureClaims {
    /// Signature index and alias object version for each required signer, in signer order.
    pub aliases: NonEmpty<(u8, Option<SequenceNumber>)>,
    pub guardian_keys_digest: Option<ZkLoginGuardianKeysDigest>,
}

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

    /// Params that contains a list of supported providers for ZKLogin and the environment (prod/test) the code runs in.
    zk_login_params: ZkLoginParams,

    /// If true, uses address aliases during signature verification.
    enable_address_aliases: bool,

    pub metrics: Arc<SignatureVerifierMetrics>,
}

/// Contains two parameters to pass in to verify a ZkLogin signature.
#[derive(Clone)]
struct ZkLoginParams {
    /// A list of supported OAuth providers for ZkLogin.
    pub supported_providers: Vec<OIDCProvider>,
    /// The environment (prod/test) the code runs in. It decides which verifying key to use in fastcrypto.
    pub env: ZkLoginEnv,
    pub zklogin_v2_auth: bool,
    /// Flag to determine whether legacy address (derived from padded address seed) should be verified.
    pub verify_legacy_zklogin_address: bool,
    // Flag to determine whether zkLogin inside multisig is accepted.
    pub accept_zklogin_in_multisig: bool,
    // Flag to determine whether passkey inside multisig is accepted.
    pub accept_passkey_in_multisig: bool,
    /// Flag to determine whether ML-DSA-65 inside multisig is accepted; fed by
    /// the `mldsa65_auth` protocol flag, which covers standalone use as well.
    pub accept_mldsa65_in_multisig: bool,
    /// Flag to determine whether secp384r1 signatures are accepted.
    pub accept_secp384r1: bool,
    /// Value that sets the upper bound for max_epoch in zkLogin signature.
    pub zklogin_max_epoch_upper_bound_delta: Option<u64>,
    /// Value that sets the upper bound for max_epoch in zkLogin V2 signature.
    pub zklogin_v2_max_epoch_upper_bound_delta: Option<u64>,
    /// Flag to determine whether additional multisig checks are performed.
    pub additional_multisig_checks: bool,
    /// Flag to determine whether additional zkLogin public identifier structure is validated.
    pub validate_zklogin_public_identifier: bool,
    /// Flag to determine whether secp256r1 public keys in the SEC1 compact encoding are rejected.
    pub secp256r1_strict_public_keys: bool,
    /// Flag to determine whether a multisig whose signature count differs from its bitmap is
    /// rejected.
    pub strict_multisig_signature_count: bool,
}

impl SignatureVerifier {
    pub fn new(
        committee: Arc<Committee>,
        object_store: Arc<dyn ObjectStore + Send + Sync>,
        metrics: Arc<SignatureVerifierMetrics>,
        supported_providers: Vec<OIDCProvider>,
        zklogin_env: ZkLoginEnv,
        zklogin_v2_auth: bool,
        verify_legacy_zklogin_address: bool,
        accept_zklogin_in_multisig: bool,
        accept_passkey_in_multisig: bool,
        accept_mldsa65_in_multisig: bool,
        accept_secp384r1: bool,
        zklogin_max_epoch_upper_bound_delta: Option<u64>,
        zklogin_v2_max_epoch_upper_bound_delta: Option<u64>,
        additional_multisig_checks: bool,
        validate_zklogin_public_identifier: bool,
        secp256r1_strict_public_keys: bool,
        strict_multisig_signature_count: bool,
        enable_address_aliases: bool,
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
            enable_address_aliases,
            metrics,
            zk_login_params: ZkLoginParams {
                supported_providers,
                env: zklogin_env,
                zklogin_v2_auth,
                verify_legacy_zklogin_address,
                accept_zklogin_in_multisig,
                accept_passkey_in_multisig,
                accept_mldsa65_in_multisig,
                accept_secp384r1,
                zklogin_max_epoch_upper_bound_delta,
                zklogin_v2_max_epoch_upper_bound_delta,
                additional_multisig_checks,
                validate_zklogin_public_identifier,
                secp256r1_strict_public_keys,
                strict_multisig_signature_count,
            },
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

    pub fn verify_tx_with_claims(
        &self,
        signed_tx: &SenderSignedData,
    ) -> SuiResult<VerifiedSignatureClaims> {
        let mut alias_versions_by_signer = Vec::new();
        let mut aliases = Vec::new();

        // Look up aliases for each address at the current version.
        let signers = signed_tx.intent_message().value.required_signers();
        for signer in signers {
            if !self.enable_address_aliases {
                alias_versions_by_signer.push((signer, None));
                aliases.push((signer, NonEmpty::singleton(signer)));
            } else {
                // Look up aliases for the signer using the derived object address.
                let address_aliases =
                    address_alias::get_address_aliases_from_store(&self.object_store, signer)?;

                alias_versions_by_signer.push((signer, address_aliases.as_ref().map(|(_, v)| *v)));
                aliases.push((
                    signer,
                    address_aliases
                        .map(|(aliases, _)| {
                            NonEmpty::from_vec(aliases.aliases.contents.clone()).unwrap_or_else(
                                || {
                                    debug_fatal!(
                                    "AddressAliases struct has empty aliases field for signer {}",
                                    signer
                                );
                                    NonEmpty::singleton(signer)
                                },
                            )
                        })
                        .unwrap_or(NonEmpty::singleton(signer)),
                ));
            }
        }

        // Resolve every referenced key before any cache hit, from the same snapshot
        // that will be used for signature verification on a miss.
        let mut indices = BTreeSet::new();
        for signature in signed_tx.tx_signatures() {
            signature.collect_guardian_indices(&mut indices)?;
        }
        let (guardian, guardian_keys) = if indices.is_empty() {
            (None, None)
        } else {
            let snapshot = GuardianSnapshot::load(&self.object_store)?;
            let digest = snapshot.keys_digest(&indices)?;
            (Some(snapshot), Some(digest))
        };
        let cache_key =
            signed_tx.full_message_digest_with_claims(&alias_versions_by_signer, guardian_keys);
        let sig_indices = self.verify_tx(signed_tx, cache_key, aliases, guardian)?;

        // Combine signature indices with alias versions.
        let result: Vec<(u8, Option<SequenceNumber>)> = sig_indices
            .into_iter()
            .zip_eq(alias_versions_by_signer.into_iter().map(|(_, seq)| seq))
            .collect();

        Ok(VerifiedSignatureClaims {
            aliases: NonEmpty::from_vec(result).expect("must have at least one required_signer"),
            guardian_keys_digest: guardian_keys,
        })
    }

    pub fn verify_tx_require_no_aliases(&self, signed_tx: &SenderSignedData) -> SuiResult {
        let claims = self.verify_tx_with_claims(signed_tx)?;
        if claims.guardian_keys_digest.is_some() {
            return Err(SuiErrorKind::InvalidRequest(
                "guardian signature requires a consensus claim".into(),
            )
            .into());
        }
        for (_, version) in claims.aliases {
            if version.is_some() {
                return Err(SuiErrorKind::AliasesChanged.into());
            }
        }
        Ok(())
    }

    fn verify_tx(
        &self,
        signed_tx: &SenderSignedData,
        digest: SenderSignedDataDigest,
        aliased_addresses: Vec<(SuiAddress, NonEmpty<SuiAddress>)>,
        guardian: Option<GuardianSnapshot>,
    ) -> SuiResult<Vec<u8>> {
        if let Some(indices) = self.signed_data_cache.get_cached(&digest) {
            return Ok(indices);
        }

        let jwks = self.jwks.read().clone();
        let mut verify_params = VerifyParams::new(
            jwks,
            self.zk_login_params.supported_providers.clone(),
            self.zk_login_params.env,
            self.zk_login_params.verify_legacy_zklogin_address,
            self.zk_login_params.accept_zklogin_in_multisig,
            self.zk_login_params.accept_passkey_in_multisig,
            self.zk_login_params.zklogin_max_epoch_upper_bound_delta,
            self.zk_login_params.additional_multisig_checks,
            self.zk_login_params.validate_zklogin_public_identifier,
        )
        .with_zklogin_v2_auth(self.zk_login_params.zklogin_v2_auth)
        .with_zklogin_v2_max_epoch_upper_bound_delta(
            self.zk_login_params.zklogin_v2_max_epoch_upper_bound_delta,
        )
        .with_mldsa65_in_multisig(self.zk_login_params.accept_mldsa65_in_multisig)
        .with_secp384r1(self.zk_login_params.accept_secp384r1)
        .with_secp256r1_strict_public_keys(self.zk_login_params.secp256r1_strict_public_keys)
        .with_strict_multisig_signature_count(self.zk_login_params.strict_multisig_signature_count);
        verify_params.guardian = guardian;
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
