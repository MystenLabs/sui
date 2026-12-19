// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use sui_crypto::Verifier;
use sui_protocol_config::ProtocolConfig;
use sui_sdk_types::Jwk;
use sui_sdk_types::JwkId;
use sui_types::signature::{AuthenticatorTrait, GenericSignature};
use tap::Pipe;

use crate::ErrorReason;
use crate::Result;
use crate::RpcError;
use crate::RpcService;
use sui_rpc::proto::google::rpc::bad_request::FieldViolation;
use sui_rpc::proto::sui::rpc::v2::VerifySignatureRequest;
use sui_rpc::proto::sui::rpc::v2::VerifySignatureResponse;
use sui_rpc::proto::sui::rpc::v2::signature_verification_service_server::SignatureVerificationService;

#[tonic::async_trait]
impl SignatureVerificationService for RpcService {
    async fn verify_signature(
        &self,
        request: tonic::Request<VerifySignatureRequest>,
    ) -> Result<tonic::Response<VerifySignatureResponse>, tonic::Status> {
        verify_signature(self, request.into_inner())
            .map(tonic::Response::new)
            .map_err(Into::into)
    }
}

#[tracing::instrument(skip(service))]
fn verify_signature(
    service: &RpcService,
    request: VerifySignatureRequest,
) -> Result<VerifySignatureResponse> {
    let signature = request
        .signature
        .as_ref()
        .ok_or_else(|| FieldViolation::new("signature").with_reason(ErrorReason::FieldMissing))?
        .pipe(sui_sdk_types::UserSignature::try_from)
        .map_err(|e| {
            FieldViolation::new("signature")
                .with_description(format!("invalid signature: {e}"))
                .with_reason(ErrorReason::FieldInvalid)
        })?;

    let bcs = request
        .message
        .as_ref()
        .ok_or_else(|| FieldViolation::new("message").with_reason(ErrorReason::FieldMissing))?;
    let (signing_digest, personal_message) = {
        let personal_message_digest = || {
            bcs.deserialize::<&[u8]>().map(|slice| {
                (
                    sui_sdk_types::PersonalMessage(slice.into()).signing_digest(),
                    true,
                )
            })
        };
        let transaction_digest = || {
            bcs.deserialize::<sui_sdk_types::Transaction>()
                .map(|transaction| (transaction.signing_digest(), false))
        };

        match bcs.name() {
            "TransactionData" => transaction_digest(),
            "PersonalMessage" => personal_message_digest(),
            _ => personal_message_digest().or_else(|_| transaction_digest()),
        }
        .map_err(|_| {
            FieldViolation::new("message")
                .with_description("invalid message")
                .with_reason(ErrorReason::FieldInvalid)
        })?
    };

    let check_address_aliases = request.check_address_aliases.unwrap_or(false);
    if check_address_aliases && request.address.is_none() {
        return Err(FieldViolation::new("address")
            .with_description("address is required when check_address_aliases is set")
            .with_reason(ErrorReason::FieldMissing)
            .into());
    }

    let mut message = VerifySignatureResponse::default();
    message.address_aliases_checked = check_address_aliases.then_some(true);

    if let Some(address) = request
        .address
        .map(|address| address.parse::<sui_sdk_types::Address>())
        .transpose()
        .map_err(|e| {
            FieldViolation::new("address")
                .with_description(format!("invalid address: {e}"))
                .with_reason(ErrorReason::FieldInvalid)
        })?
    {
        //TODO add function in sui_sdk_types crate to do this
        let derived_addresses = match &signature {
            sui_sdk_types::UserSignature::Simple(simple_signature) => match simple_signature {
                sui_sdk_types::SimpleSignature::Ed25519 { public_key, .. } => {
                    [Some(public_key.derive_address()), None]
                }
                sui_sdk_types::SimpleSignature::Secp256k1 { public_key, .. } => {
                    [Some(public_key.derive_address()), None]
                }
                sui_sdk_types::SimpleSignature::Secp256r1 { public_key, .. } => {
                    [Some(public_key.derive_address()), None]
                }
                sui_sdk_types::SimpleSignature::MlDsa65 { public_key, .. } => {
                    [Some(public_key.derive_address()), None]
                }
                sui_sdk_types::SimpleSignature::Secp384r1 { public_key, .. } => {
                    [Some(public_key.derive_address()), None]
                }
                _ => {
                    return Err(RpcError::new(
                        tonic::Code::Internal,
                        "unknown signature scheme",
                    ));
                }
            },
            sui_sdk_types::UserSignature::Multisig(multisig) => {
                [Some(multisig.committee().derive_address()), None]
            }
            sui_sdk_types::UserSignature::ZkLogin(z) => {
                let id = z.inputs.public_identifier();
                [
                    Some(id.derive_address_padded()),
                    Some(id.derive_address_unpadded()),
                ]
            }
            sui_sdk_types::UserSignature::VersionedZkLogin(z) => {
                [Some(z.public_identifier().derive_address()), None]
            }
            sui_sdk_types::UserSignature::Passkey(p) => {
                [Some(p.public_key().derive_address()), None]
            }
            _ => {
                return Err(RpcError::new(
                    tonic::Code::Internal,
                    "unknown signature scheme",
                ));
            }
        };

        let first_derived_address = derived_addresses[0].unwrap();

        let authorized_addresses = if check_address_aliases {
            address_aliases(service, address)?
        } else {
            vec![address]
        };

        // If none of the possible derived addresses match we need to return that this is invalid
        if !derived_addresses
            .into_iter()
            .flatten()
            .any(|derived_address| authorized_addresses.contains(&derived_address))
        {
            message.is_valid = Some(false);
            message.reason = Some(if check_address_aliases {
                format!(
                    "derived address `{}` is not an alias of `{}`",
                    first_derived_address, address
                )
            } else {
                format!(
                    "provided address `{}` does not match derived address `{}`",
                    address, first_derived_address
                )
            });
            return Ok(message);
        }
    }

    // Building the zklogin verifier when the signature can actually contain a zklogin signature.
    let mut verifier = sui_crypto::UserSignatureVerifier::new();
    if signature_may_contain_zklogin(&signature) {
        let system_state = service.reader.get_system_state_summary()?;
        let protocol_config = ProtocolConfig::get_for_version_if_supported(
            system_state.protocol_version.into(),
            service.chain_id().chain(),
        )
        .ok_or_else(|| {
            RpcError::new(
                tonic::Code::Internal,
                format!(
                    "protocol version {} is not supported",
                    system_state.protocol_version
                ),
            )
        })?;
        let authenticator = match GenericSignature::try_from(signature.clone()) {
            Ok(authenticator) => authenticator,
            Err(error) => {
                message.is_valid = Some(false);
                message.reason = Some(error.to_string());
                return Ok(message);
            }
        };
        if let Err(error) = authenticator.verify_user_authenticator_epoch(
            system_state.epoch,
            protocol_config.zklogin_max_epoch_upper_bound_delta(),
            protocol_config.zklogin_v2_max_epoch_upper_bound_delta(),
        ) {
            message.is_valid = Some(false);
            message.reason = Some(error.to_string());
            return Ok(message);
        }
        let zklogin = build_zklogin_verifier(service, &request.jwks)?;
        // The standalone SDK verifier has no trusted registry. Use the same
        // verification path as validators for enclave signatures, including multisig.
        match authenticator.uses_guardian() {
            Ok(false) => verifier.with_zklogin_verifier(zklogin),
            required => {
                let result = required.and_then(|_| {
                    verify_guardian_signature(
                        service,
                        &authenticator,
                        &zklogin,
                        bcs,
                        personal_message,
                        system_state.epoch,
                    )
                });
                message.is_valid = Some(result.is_ok());
                message.reason = result.err().map(|err| err.to_string());
                return Ok(message);
            }
        };
    }

    match verifier.verify(&signing_digest, &signature) {
        Ok(()) => message.is_valid = Some(true),
        Err(error) => {
            message.is_valid = Some(false);
            message.reason = Some(error.to_string());
        }
    }

    Ok(message)
}

fn verify_guardian_signature(
    service: &RpcService,
    authenticator: &GenericSignature,
    zklogin: &sui_crypto::zklogin::ZkloginVerifier,
    bcs: &sui_rpc::proto::sui::rpc::v2::Bcs,
    personal_message: bool,
    epoch: u64,
) -> sui_types::error::SuiResult {
    use fastcrypto_zkp::bn254::{
        zk_login::{JWK, JwkId},
        zk_login_api::ZkLoginEnv,
    };
    use shared_crypto::intent::{Intent, IntentMessage, PersonalMessage};
    use std::sync::Arc;
    use sui_types::signature::VerifyParams;
    use sui_types::signature_verification::VerifiedDigestCache;
    use sui_types::zklogin_guardian::GuardianSnapshot;
    let params = VerifyParams {
        zklogin_v2_auth: true,
        guardian: Some(GuardianSnapshot::load(service.reader.inner())?),
        zk_login_env: match service.chain_id().chain() {
            sui_protocol_config::Chain::Unknown => ZkLoginEnv::Test,
            _ => ZkLoginEnv::Prod,
        },
        oidc_provider_jwks: zklogin
            .jwks()
            .iter()
            .map(|(id, key)| {
                (
                    JwkId::new(id.iss.clone(), id.kid.clone()),
                    JWK {
                        kty: key.kty.clone(),
                        e: key.e.clone(),
                        n: key.n.clone(),
                        alg: key.alg.clone(),
                    },
                )
            })
            .collect(),
        ..Default::default()
    };
    let address = sui_types::base_types::SuiAddress::try_from(authenticator)?;
    let cache = Arc::new(VerifiedDigestCache::new_empty());

    if personal_message {
        let data = bcs
            .deserialize::<PersonalMessage>()
            .map_err(|e| sui_types::error::SuiErrorKind::InvalidRequest(e.to_string()))?;
        authenticator.verify_authenticator(
            &IntentMessage::new(Intent::personal_message(), data),
            address,
            epoch,
            &params,
            cache,
        )
    } else {
        let data = bcs
            .deserialize::<sui_types::transaction::TransactionData>()
            .map_err(|e| sui_types::error::SuiErrorKind::InvalidRequest(e.to_string()))?;
        authenticator.verify_authenticator(
            &IntentMessage::new(Intent::sui_transaction(), data),
            address,
            epoch,
            &params,
            cache,
        )
    }
}

/// A configured alias set replaces `address`; without one, `address` is its own sole alias.
fn address_aliases(
    service: &RpcService,
    address: sui_sdk_types::Address,
) -> Result<Vec<sui_sdk_types::Address>> {
    let Some(aliases) = service.reader.get_address_aliases(address.into())? else {
        return Ok(vec![address]);
    };

    Ok(aliases
        .aliases
        .contents
        .into_iter()
        .map(sui_sdk_types::Address::from)
        .collect())
}

fn signature_may_contain_zklogin(signature: &sui_sdk_types::UserSignature) -> bool {
    match signature {
        sui_sdk_types::UserSignature::ZkLogin(_)
        | sui_sdk_types::UserSignature::VersionedZkLogin(_) => true,
        sui_sdk_types::UserSignature::Multisig(multisig) => {
            multisig.committee().members().iter().any(|member| {
                matches!(
                    member.public_key(),
                    sui_sdk_types::MultisigMemberPublicKey::ZkLogin(_)
                        | sui_sdk_types::MultisigMemberPublicKey::VersionedZkLogin(_)
                )
            })
        }
        _ => false,
    }
}

fn build_zklogin_verifier(
    service: &RpcService,
    request_jwks: &[sui_rpc::proto::sui::rpc::v2::ActiveJwk],
) -> Result<sui_crypto::zklogin::ZkloginVerifier> {
    // If jwks from the request is empty we load the current set of active jwks that are onchain
    let jwks = {
        let mut jwks = request_jwks
            .iter()
            .enumerate()
            .map(|(i, jwk)| {
                let jwk = sui_sdk_types::ActiveJwk::try_from(jwk).map_err(|e| {
                    FieldViolation::new_at("jwks", i)
                        .with_description(e.to_string())
                        .with_reason(ErrorReason::FieldInvalid)
                })?;
                Ok((jwk.jwk_id, jwk.jwk))
            })
            .collect::<Result<HashMap<JwkId, Jwk>>>()?;

        if jwks.is_empty()
            && let Some(authenticator_state) = service.reader.get_authenticator_state()?
        {
            jwks.extend(
                authenticator_state
                    .active_jwks
                    .into_iter()
                    .map(sui_sdk_types::ActiveJwk::from)
                    .map(|active_jwk| (active_jwk.jwk_id, active_jwk.jwk)),
            );
        }

        jwks
    };

    let chain = service.chain_id().chain();
    let mut zklogin_verifier = match chain {
        sui_protocol_config::Chain::Mainnet | sui_protocol_config::Chain::Testnet => {
            sui_crypto::zklogin::ZkloginVerifier::new_mainnet()
        }
        sui_protocol_config::Chain::Unknown => sui_crypto::zklogin::ZkloginVerifier::new_dev(),
    };

    *zklogin_verifier.jwks_mut() = jwks;
    Ok(zklogin_verifier)
}
