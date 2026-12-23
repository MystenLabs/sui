// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

pub(crate) mod multisig;
pub(crate) mod passkey;
pub(crate) mod zklogin;

use async_graphql::{Object, SimpleObject, Union};
use sui_types::crypto::{SignatureScheme as NativeSignatureScheme, SuiSignature};
use sui_types::multisig::MultiSig;
use sui_types::signature::GenericSignature;

use crate::api::scalars::base64::Base64;
use crate::api::types::user_signature::multisig::MultisigSignature;
use crate::api::types::user_signature::passkey::PasskeySignature;
use crate::api::types::user_signature::zklogin::{ZkLoginSignature, ZkLoginV2Signature};

/// The structured details of a signature, varying by scheme.
#[derive(Union, Clone)]
pub(crate) enum SignatureScheme {
    Ed25519(Ed25519Signature),
    Secp256k1(Secp256k1Signature),
    Secp256r1(Secp256r1Signature),
    Multisig(MultisigSignature),
    ZkLogin(ZkLoginSignature),
    Passkey(PasskeySignature),
    MlDsa65(MlDsa65Signature),
    Secp384r1(Secp384r1Signature),
    ZkLoginV2(ZkLoginV2Signature),
}

/// A user signature for a transaction.
#[derive(Clone)]
pub(crate) struct UserSignature {
    pub(crate) native: GenericSignature,
}

#[Object]
impl UserSignature {
    /// The signature bytes, Base64-encoded.
    /// For simple signatures: flag || signature || pubkey
    /// For complex signatures: flag || bcs_serialized_struct
    async fn signature_bytes(&self) -> Option<Base64> {
        Some(Base64(self.native.as_ref().to_vec()))
    }

    /// The structured signature details, parsed by scheme.
    async fn scheme(&self) -> Option<SignatureScheme> {
        match &self.native {
            GenericSignature::Signature(s) => simple_signature_to_scheme(s),
            GenericSignature::MultiSig(m) => Some(SignatureScheme::Multisig(m.into())),
            GenericSignature::MultiSigLegacy(m) => MultiSig::try_from(m.clone())
                .ok()
                .map(|ms| SignatureScheme::Multisig((&ms).into())),
            GenericSignature::ZkLoginAuthenticator(z) => {
                Some(SignatureScheme::ZkLogin(ZkLoginSignature {
                    native: z.clone(),
                }))
            }
            GenericSignature::VersionedZkLoginAuthenticator(z) => {
                Some(SignatureScheme::ZkLoginV2(ZkLoginV2Signature {
                    native: z.clone(),
                }))
            }
            GenericSignature::PasskeyAuthenticator(p) => {
                Some(SignatureScheme::Passkey(PasskeySignature {
                    native: p.clone(),
                }))
            }
        }
    }
}

impl UserSignature {
    pub(crate) fn from_generic_signature(signature: GenericSignature) -> Self {
        Self { native: signature }
    }
}

/// An Ed25519 signature.
#[derive(SimpleObject, Clone)]
pub(crate) struct Ed25519Signature {
    /// The raw signature bytes.
    signature: Option<Base64>,
    /// The public key bytes.
    public_key: Option<Base64>,
}

/// A Secp256k1 signature.
#[derive(SimpleObject, Clone)]
pub(crate) struct Secp256k1Signature {
    /// The raw signature bytes.
    signature: Option<Base64>,
    /// The public key bytes.
    public_key: Option<Base64>,
}

/// A Secp256r1 signature.
#[derive(SimpleObject, Clone)]
pub(crate) struct Secp256r1Signature {
    /// The raw signature bytes.
    signature: Option<Base64>,
    /// The public key bytes.
    public_key: Option<Base64>,
}

/// An ML-DSA-65 (FIPS 204) signature.
#[derive(SimpleObject, Clone)]
pub(crate) struct MlDsa65Signature {
    /// The raw signature bytes.
    signature: Option<Base64>,
    /// The public key bytes.
    public_key: Option<Base64>,
}

/// A Secp384r1 (NIST P-384) signature.
#[derive(SimpleObject, Clone)]
pub(crate) struct Secp384r1Signature {
    /// The raw signature bytes.
    signature: Option<Base64>,
    /// The public key bytes.
    public_key: Option<Base64>,
}

/// Converts a native `Signature` (ed25519/secp256k1/secp256r1/mldsa65/secp384r1) into the
/// corresponding `SignatureScheme` union variant.
pub(crate) fn simple_signature_to_scheme(
    sig: &sui_types::crypto::Signature,
) -> Option<SignatureScheme> {
    let signature = Some(Base64(sig.signature_bytes().to_vec()));
    let public_key = Some(Base64(sig.public_key_bytes().to_vec()));

    match sig.scheme() {
        NativeSignatureScheme::ED25519 => Some(SignatureScheme::Ed25519(Ed25519Signature {
            signature,
            public_key,
        })),
        NativeSignatureScheme::Secp256k1 => Some(SignatureScheme::Secp256k1(Secp256k1Signature {
            signature,
            public_key,
        })),
        NativeSignatureScheme::Secp256r1 => Some(SignatureScheme::Secp256r1(Secp256r1Signature {
            signature,
            public_key,
        })),
        NativeSignatureScheme::MLDSA65 => Some(SignatureScheme::MlDsa65(MlDsa65Signature {
            signature,
            public_key,
        })),
        NativeSignatureScheme::Secp384r1 => Some(SignatureScheme::Secp384r1(Secp384r1Signature {
            signature,
            public_key,
        })),
        _ => None,
    }
}
