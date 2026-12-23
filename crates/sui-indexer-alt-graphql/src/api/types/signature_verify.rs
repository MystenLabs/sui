// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use anyhow::Context as _;
use async_graphql::Context;
use async_graphql::Enum;
use async_graphql::SimpleObject;
use futures::future::OptionFuture;
use futures::join;
use imbl::hashmap::Entry;
use imbl::hashmap::HashMap;
use shared_crypto::intent::Intent;
use shared_crypto::intent::IntentMessage;
use shared_crypto::intent::PersonalMessage;
use sui_types::SUI_AUTHENTICATOR_STATE_ADDRESS;
use sui_types::TypeTag;
use sui_types::address_alias::AddressAliases;
use sui_types::address_alias::address_aliases_object_id;
use sui_types::authenticator_state::ActiveJwk;
use sui_types::authenticator_state::AuthenticatorStateInner;
use sui_types::base_types::SuiAddress as NativeSuiAddress;
use sui_types::crypto::ToFromBytes;
use sui_types::dynamic_field::DynamicFieldType;
use sui_types::signature::GenericSignature;
use sui_types::signature::VerifyParams;
use sui_types::signature_verification::VerifiedDigestCache;
use sui_types::transaction::TransactionData;
use sui_types::zklogin_guardian::GuardianSnapshot;
use sui_types::zklogin_guardian::guardian_object_ids;
use tracing::warn;

use crate::api::scalars::base64::Base64;
use crate::api::scalars::sui_address::SuiAddress;
use crate::api::scalars::type_filter::TypeInput;
use crate::api::types::dynamic_field::DynamicField;
use crate::api::types::epoch::Epoch;
use crate::api::types::object::Object;
use crate::config::ZkLoginConfig;
use crate::error::RpcError;
use crate::error::bad_user_input;
use crate::error::upcast;
use crate::scope::Scope;

/// An enum that specifies the intent scope for signature verification.
#[derive(Enum, Copy, Clone, Eq, PartialEq)]
pub(crate) enum IntentScope {
    /// Indicates that the bytes are to be parsed as transaction data bytes.
    TransactionData,
    /// Indicates that the bytes are to be parsed as a personal message.
    PersonalMessage,
}

/// The result of signature verification.
#[derive(SimpleObject, Clone, Debug)]
pub(crate) struct SignatureVerifyResult {
    /// Whether the signature was verified successfully.
    pub success: Option<bool>,
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum Error {
    #[error("Cannot parse signature")]
    BadSignature,

    #[error("Not a zkLogin signature")]
    NotZkLogin,

    #[error("Failed to deserialize TransactionData from bytes")]
    NotTransactionData,

    #[error("Verification failed: {0}")]
    VerificationFailed(String),

    #[error("Verification failed: signature from {signer} is not an alias of {author}")]
    NotAnAlias {
        signer: NativeSuiAddress,
        author: NativeSuiAddress,
    },
}

/// Fetch active JWKs from the on-chain authenticator state. This reads from the indexed store
/// to maintain checkpoint consistency with other GraphQL queries.
pub(crate) async fn fetch_jwks(
    ctx: &Context<'_>,
    scope: Scope,
) -> Result<
    HashMap<fastcrypto_zkp::bn254::zk_login::JwkId, fastcrypto_zkp::bn254::zk_login::JWK>,
    RpcError,
> {
    let jwk_object = DynamicField::by_serialized_name(
        ctx,
        scope,
        SUI_AUTHENTICATOR_STATE_ADDRESS.into(),
        DynamicFieldType::DynamicField,
        TypeInput(TypeTag::U64),
        Base64(bcs::to_bytes(&1u64).unwrap()),
    )
    .await?
    .context("JWK dynamic field not found")?;

    let authenticator_field = jwk_object
        .native(ctx)
        .await?
        .as_ref()
        .context("Couldn't fetch JWK dynamic field contents")?;

    let authenticator_jwks: AuthenticatorStateInner =
        bcs::from_bytes(&authenticator_field.value_bytes)
            .context("Failed to deserialize JWK dynamic field contents")?;

    let mut jwks = HashMap::new();
    for ActiveJwk { jwk_id, jwk, .. } in authenticator_jwks.active_jwks {
        match jwks.entry(jwk_id.clone()) {
            Entry::Occupied(_) => {
                warn!("JWK with kid {jwk_id:?} already exists, skipping");
            }
            Entry::Vacant(entry) => {
                entry.insert(jwk.clone());
            }
        }
    }

    Ok(jwks)
}

/// Load the registry at the same checkpoint as the JWKs and aliases.
pub(crate) async fn fetch_guardian(
    ctx: &Context<'_>,
    scope: Scope,
    signature: &GenericSignature,
) -> Result<Option<GuardianSnapshot>, RpcError<Error>> {
    if !signature
        .uses_guardian()
        .map_err(|_| bad_user_input(Error::BadSignature))?
    {
        return Ok(None);
    }

    let scope = scope.without_root_bound();
    let [wrapper_id, inner_id] = guardian_object_ids();
    let wrapper = Object::latest(ctx, scope.clone(), wrapper_id.into())
        .await
        .map_err(upcast)?
        .ok_or_else(|| {
            bad_user_input(Error::VerificationFailed(
                "missing guardian registry".into(),
            ))
        })?;
    let inner = Object::latest(ctx, scope, inner_id.into())
        .await
        .map_err(upcast)?
        .context("Guardian registry inner field missing")?;

    let mut objects = Vec::with_capacity(2);
    for object in [wrapper, inner] {
        objects.push(
            object
                .contents(ctx)
                .await
                .map_err(upcast)?
                .context("Guardian registry contents missing")?
                .clone(),
        );
    }
    Ok(Some(
        GuardianSnapshot::load(&objects.as_slice()).context("Invalid guardian registry")?,
    ))
}

/// Verification params to use for checks in RPC. These parameters are more permissive than how the
/// chain may be configured at any one point in time, because the RPC at time T needs to accept
/// requests to verify signatures from all times less than or equal to T.
pub(crate) fn verification_params(
    config: &ZkLoginConfig,
    jwks: HashMap<fastcrypto_zkp::bn254::zk_login::JwkId, fastcrypto_zkp::bn254::zk_login::JWK>,
    signature: &GenericSignature,
) -> VerifyParams {
    // V2 became available after both checks were enabled by validators. Keep older
    // signature verification compatible with the rules in effect when it was signed.
    let uses_v2 = signature.uses_zklogin_v2();
    VerifyParams::new(
        jwks,
        vec![],
        config.env,
        true,
        true,
        true,
        config.max_epoch_upper_bound_delta,
        true,
        true,
    )
    // Fastcrypto still rejects V2 in production until a production verifying key is available.
    .with_zklogin_v2_auth(true)
    .with_zklogin_v2_max_epoch_upper_bound_delta(config.v2_max_epoch_upper_bound_delta)
    .with_mldsa65_in_multisig(true)
    .with_secp384r1(true)
    .with_secp256r1_strict_public_keys(uses_v2)
    .with_strict_multisig_signature_count(uses_v2)
}

/// Verify any supported signature type locally.
pub(crate) async fn verify_signature(
    ctx: &Context<'_>,
    scope: Scope,
    Base64(message): Base64,
    Base64(signature): Base64,
    intent_scope: IntentScope,
    author: SuiAddress,
    check_address_aliases: bool,
) -> Result<SignatureVerifyResult, RpcError<Error>> {
    let config: &ZkLoginConfig = ctx.data()?;

    let sig = GenericSignature::from_bytes(&signature)
        .map_err(|_| bad_user_input(Error::BadSignature))?;

    let epoch = Epoch::fetch(ctx, scope.clone(), None)
        .await
        .map_err(upcast)?
        .context("Failed to fetch current Epoch")?;

    let aliases: OptionFuture<_> = check_address_aliases
        .then(|| address_aliases(ctx, scope.clone(), author))
        .into();
    let (jwks, aliases, guardian) = join!(
        fetch_jwks(ctx, scope.clone()),
        aliases,
        fetch_guardian(ctx, scope, &sig)
    );
    let jwks = jwks.map_err(upcast)?;

    let signer = match aliases.transpose().map_err(upcast)? {
        Some(aliases) => {
            let derived =
                derived_addresses(&sig).map_err(|_| bad_user_input(Error::BadSignature))?;
            *derived
                .iter()
                .find(|address| aliases.contains(address))
                .ok_or_else(|| {
                    bad_user_input(Error::NotAnAlias {
                        signer: derived[0],
                        author: author.into(),
                    })
                })?
        }
        None => author.into(),
    };

    let mut params = verification_params(config, jwks, &sig);
    params.guardian = guardian?;

    match intent_scope {
        IntentScope::TransactionData => sig.verify_authenticator(
            &IntentMessage::new(
                Intent::sui_transaction(),
                bcs::from_bytes::<TransactionData>(&message)
                    .map_err(|_| bad_user_input(Error::NotTransactionData))?,
            ),
            signer,
            epoch.epoch_id,
            &params,
            Arc::new(VerifiedDigestCache::new_empty()),
        ),
        IntentScope::PersonalMessage => sig.verify_authenticator(
            &IntentMessage::new(Intent::personal_message(), PersonalMessage { message }),
            signer,
            epoch.epoch_id,
            &params,
            Arc::new(VerifiedDigestCache::new_empty()),
        ),
    }
    .map_err(|e| bad_user_input(Error::VerificationFailed(e.to_string())))?;

    Ok(SignatureVerifyResult {
        success: Some(true),
    })
}

/// A configured alias set replaces `address`; without one, `address` is its own sole alias.
async fn address_aliases(
    ctx: &Context<'_>,
    scope: Scope,
    address: SuiAddress,
) -> Result<Vec<NativeSuiAddress>, RpcError> {
    let aliases_id = address_aliases_object_id(address.into())
        .context("Failed to derive address aliases object ID")?;

    let Some(object) = Object::latest(ctx, scope.without_root_bound(), aliases_id.into()).await?
    else {
        return Ok(vec![address.into()]);
    };

    let contents = object
        .contents(ctx)
        .await?
        .context("Failed to fetch address aliases object contents")?
        .data
        .try_as_move()
        .context("Address aliases object is not a Move object")?;

    let aliases: AddressAliases = bcs::from_bytes(contents.contents())
        .context("Failed to deserialize address aliases object")?;

    Ok(aliases.aliases.contents)
}

/// The addresses `signature` can sign for. zkLogin signatures cover both the unpadded and padded
/// address derivations.
fn derived_addresses(signature: &GenericSignature) -> anyhow::Result<Vec<NativeSuiAddress>> {
    let mut addresses = vec![NativeSuiAddress::try_from(signature)?];
    if let GenericSignature::ZkLoginAuthenticator(zklogin) = signature {
        addresses.push(NativeSuiAddress::try_from_padded(&zklogin.inputs)?);
    }
    Ok(addresses)
}

#[cfg(test)]
mod tests {
    use sui_types::crypto::Signature;
    use sui_types::crypto::SignatureScheme;
    use sui_types::crypto::SuiKeyPair;
    use sui_types::multisig::MultiSig;
    use sui_types::multisig::MultiSigPublicKey;
    use sui_types::utils::load_zklogin_v2_test_vector;
    use sui_types::zk_login_authenticator::ZkLoginAuthenticator;
    use sui_types::zk_login_authenticator::ZkLoginWithEnclave;
    use sui_types::zk_login_util::get_zklogin_inputs;

    use super::*;

    /// The RPC does not check that the signature count matches the bitmap, so `MultiSig` has to
    /// reject a zkLogin signature that the bitmap does not mark and that no network accepts.
    #[test]
    fn multisig_with_unmarked_zklogin_secp384r1_key_fails() {
        let keypair = |scheme: SignatureScheme, secret: &[u8]| {
            SuiKeyPair::from_bytes(&[&[scheme.flag()], secret].concat()).unwrap()
        };
        let ed25519 = keypair(SignatureScheme::ED25519, &[8; 32]);
        let secp384r1 = keypair(SignatureScheme::Secp384r1, &[7; 48]);
        let message = IntentMessage::new(
            Intent::personal_message(),
            PersonalMessage {
                message: b"hello".to_vec(),
            },
        );
        let ed25519_signature =
            GenericSignature::Signature(Signature::new_secure(&message, &ed25519));
        let zklogin_signature = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
            get_zklogin_inputs(),
            /* max_epoch = */ 10,
            Signature::new_secure(&message, &secp384r1),
        ));
        let committee =
            MultiSigPublicKey::new(vec![ed25519.public()], vec![1], /* threshold = */ 1).unwrap();
        let author = NativeSuiAddress::from(&committee);
        let verify = |signatures: &[&GenericSignature]| {
            let signatures = signatures.iter().map(|s| s.to_compressed().unwrap());
            let multisig = MultiSig::insecure_new(
                signatures.collect(),
                /* bitmap = */ 0b1,
                committee.clone(),
            );
            let signature = GenericSignature::MultiSig(multisig);
            signature.verify_authenticator(
                &message,
                author,
                /* epoch = */ 0,
                &verification_params(&ZkLoginConfig::default(), HashMap::new(), &signature),
                Arc::new(VerifiedDigestCache::new_empty()),
            )
        };

        verify(&[&ed25519_signature]).unwrap();
        let error = verify(&[&ed25519_signature, &zklogin_signature]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("secp384r1 ephemeral key not supported inside multisig"),
            "{error}"
        );
    }

    #[test]
    fn v2_multisig_requires_matching_signature_count() {
        let message = IntentMessage::new(
            Intent::personal_message(),
            PersonalMessage { message: vec![] },
        );
        let ed25519 = SuiKeyPair::from_bytes(
            &[&[SignatureScheme::ED25519.flag()][..], &[8; 32][..]].concat(),
        )
        .unwrap();
        let (_, v2_key, _, _) = load_zklogin_v2_test_vector();
        let committee =
            MultiSigPublicKey::new(vec![ed25519.public(), v2_key], vec![1, 1], 1).unwrap();
        let ed_signature = GenericSignature::Signature(Signature::new_secure(&message, &ed25519));
        let multisig = MultiSig::insecure_new(
            vec![ed_signature.to_compressed().unwrap(); 2],
            0b01,
            committee.clone(),
        );
        let signature = GenericSignature::MultiSig(multisig);
        let params = verification_params(&ZkLoginConfig::default(), HashMap::new(), &signature);
        assert!(params.strict_multisig_signature_count);
        assert!(params.secp256r1_strict_public_keys);
        let error = signature
            .verify_authenticator(
                &message,
                NativeSuiAddress::from(&committee),
                0,
                &params,
                Arc::new(VerifiedDigestCache::new_empty()),
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not match bitmap member count"),
            "{error}"
        );
    }

    #[test]
    fn v2_standalone_uses_strict_p256_keys_without_changing_v1() {
        let message = IntentMessage::new(
            Intent::personal_message(),
            PersonalMessage { message: vec![] },
        );
        let (signer, _, inputs, _) = load_zklogin_v2_test_vector();
        let v2 = GenericSignature::from(
            ZkLoginWithEnclave::new(inputs, Signature::new_secure(&message, &signer)).unwrap(),
        );
        let v1 = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
            get_zklogin_inputs(),
            10,
            Signature::new_secure(&message, &signer),
        ));
        let v1_params = verification_params(&ZkLoginConfig::default(), HashMap::new(), &v1);
        assert!(!v1_params.secp256r1_strict_public_keys);
        assert!(!v1_params.strict_multisig_signature_count);
        let v2_params = verification_params(&ZkLoginConfig::default(), HashMap::new(), &v2);
        assert!(v2_params.secp256r1_strict_public_keys);
        assert!(v2_params.strict_multisig_signature_count);
    }
}
