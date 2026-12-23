// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use async_graphql::{SimpleObject, Union};
use sui_types::crypto::{CompressedSignature, PublicKey};
use sui_types::multisig::MultiSig;

use crate::api::scalars::base64::Base64;
use crate::api::types::user_signature::passkey::PasskeySignature;
use crate::api::types::user_signature::zklogin::ZkLoginSignature;
use crate::api::types::user_signature::{
    Ed25519Signature, MlDsa65Signature, Secp256k1Signature, Secp256r1Signature, Secp384r1Signature,
    SignatureScheme,
};

/// An aggregated multisig signature.
#[derive(SimpleObject, Clone)]
pub(crate) struct MultisigSignature {
    /// The individual member signatures, one per signer who participated.
    /// Compressed signatures within a multisig do not include the signer's public key,
    /// so `publicKey` will be `null` for simple signature schemes (Ed25519, Secp256k1, Secp256r1, ML-DSA-65,
    /// Secp384r1).
    signatures: Option<Vec<SignatureScheme>>,
    /// A bitmap indicating which members of the committee signed.
    bitmap: Option<u16>,
    /// The multisig committee (public keys + weights + threshold).
    committee: Option<MultisigCommittee>,
}

/// The multisig committee definition.
#[derive(SimpleObject, Clone)]
pub(crate) struct MultisigCommittee {
    /// The committee members (public key + weight).
    members: Option<Vec<MultisigMember>>,
    /// The threshold number of weight needed for a valid multisig.
    threshold: Option<u16>,
}

/// A single member of a multisig committee.
#[derive(SimpleObject, Clone)]
pub(crate) struct MultisigMember {
    /// The member's public key.
    public_key: Option<MultisigMemberPublicKey>,
    /// The member's weight in the committee.
    weight: Option<u8>,
}

/// A multisig member's public key, varying by scheme.
#[derive(Union, Clone)]
pub(crate) enum MultisigMemberPublicKey {
    Ed25519(Ed25519PublicKey),
    Secp256k1(Secp256k1PublicKey),
    Secp256r1(Secp256r1PublicKey),
    Passkey(PasskeyPublicKey),
    ZkLogin(ZkLoginPublicIdentifier),
    MlDsa65(MlDsa65PublicKey),
    Secp384r1(Secp384r1PublicKey),
}

/// An Ed25519 public key.
#[derive(SimpleObject, Clone)]
pub(crate) struct Ed25519PublicKey {
    /// The raw public key bytes.
    bytes: Option<Base64>,
}

/// An ML-DSA-65 (FIPS 204) public key.
#[derive(SimpleObject, Clone)]
pub(crate) struct MlDsa65PublicKey {
    /// The raw public key bytes.
    bytes: Option<Base64>,
}

/// A Secp256k1 public key.
#[derive(SimpleObject, Clone)]
pub(crate) struct Secp256k1PublicKey {
    /// The raw public key bytes.
    bytes: Option<Base64>,
}

/// A Secp256r1 public key.
#[derive(SimpleObject, Clone)]
pub(crate) struct Secp256r1PublicKey {
    /// The raw public key bytes.
    bytes: Option<Base64>,
}

/// A Secp384r1 (NIST P-384) public key.
#[derive(SimpleObject, Clone)]
pub(crate) struct Secp384r1PublicKey {
    /// The raw public key bytes.
    bytes: Option<Base64>,
}

/// A Passkey public key.
#[derive(SimpleObject, Clone)]
pub(crate) struct PasskeyPublicKey {
    /// The raw public key bytes.
    bytes: Option<Base64>,
}

/// A zkLogin public identifier, containing the OAuth issuer and address seed.
#[derive(SimpleObject, Clone, Default)]
pub(crate) struct ZkLoginPublicIdentifier {
    /// The OAuth provider issuer string (e.g. "https://accounts.google.com").
    pub(crate) iss: Option<String>,
    /// The address seed as a decimal string.
    pub(crate) address_seed: Option<String>,
}

impl From<&MultiSig> for MultisigSignature {
    fn from(m: &MultiSig) -> Self {
        Self {
            signatures: Some(
                m.get_sigs()
                    .iter()
                    .filter_map(compressed_signature_to_scheme)
                    .collect(),
            ),
            bitmap: Some(m.get_bitmap()),
            committee: Some(MultisigCommittee::from(m.get_pk())),
        }
    }
}

/// Converts a `CompressedSignature` into a `SignatureScheme`.
/// Compressed signatures within a multisig do not include the signer's public key,
/// so `public_key` will be `None` for simple signature schemes.
fn compressed_signature_to_scheme(sig: &CompressedSignature) -> Option<SignatureScheme> {
    match sig {
        CompressedSignature::Ed25519(b) => Some(SignatureScheme::Ed25519(Ed25519Signature {
            signature: Some(Base64(b.0.to_vec())),
            public_key: None,
        })),
        CompressedSignature::Secp256k1(b) => Some(SignatureScheme::Secp256k1(Secp256k1Signature {
            signature: Some(Base64(b.0.to_vec())),
            public_key: None,
        })),
        CompressedSignature::Secp256r1(b) => Some(SignatureScheme::Secp256r1(Secp256r1Signature {
            signature: Some(Base64(b.0.to_vec())),
            public_key: None,
        })),
        CompressedSignature::ZkLogin(b) => {
            bcs::from_bytes::<sui_types::zk_login_authenticator::ZkLoginAuthenticator>(&b.0)
                .ok()
                .map(|native| SignatureScheme::ZkLogin(ZkLoginSignature { native }))
        }
        CompressedSignature::ZkLoginV2(_) => None,
        CompressedSignature::Passkey(b) => {
            bcs::from_bytes::<sui_types::passkey_authenticator::PasskeyAuthenticator>(&b.0)
                .ok()
                .map(|native| SignatureScheme::Passkey(PasskeySignature { native }))
        }
        CompressedSignature::MLDSA65(b) => Some(SignatureScheme::MlDsa65(MlDsa65Signature {
            signature: Some(Base64(b.0.to_vec())),
            public_key: None,
        })),
        CompressedSignature::Secp384r1(b) => Some(SignatureScheme::Secp384r1(Secp384r1Signature {
            signature: Some(Base64(b.0.to_vec())),
            public_key: None,
        })),
    }
}

impl From<&sui_types::multisig::MultiSigPublicKey> for MultisigCommittee {
    fn from(pk: &sui_types::multisig::MultiSigPublicKey) -> Self {
        Self {
            members: Some(
                pk.pubkeys()
                    .iter()
                    .map(|(public_key, weight)| MultisigMember {
                        public_key: Some(MultisigMemberPublicKey::from(public_key)),
                        weight: Some(*weight),
                    })
                    .collect(),
            ),
            threshold: Some(*pk.threshold()),
        }
    }
}

impl From<&PublicKey> for MultisigMemberPublicKey {
    fn from(pk: &PublicKey) -> Self {
        match pk {
            PublicKey::Ed25519(_) => MultisigMemberPublicKey::Ed25519(Ed25519PublicKey {
                bytes: Some(Base64(pk.as_ref().to_vec())),
            }),
            PublicKey::Secp256k1(_) => MultisigMemberPublicKey::Secp256k1(Secp256k1PublicKey {
                bytes: Some(Base64(pk.as_ref().to_vec())),
            }),
            PublicKey::Secp256r1(_) => MultisigMemberPublicKey::Secp256r1(Secp256r1PublicKey {
                bytes: Some(Base64(pk.as_ref().to_vec())),
            }),
            PublicKey::Passkey(_) => MultisigMemberPublicKey::Passkey(PasskeyPublicKey {
                bytes: Some(Base64(pk.as_ref().to_vec())),
            }),
            PublicKey::ZkLogin(z) => {
                // Convert through sui_sdk_types for clean field extraction.
                MultisigMemberPublicKey::ZkLogin(
                    sui_sdk_types::ZkLoginPublicIdentifier::try_from(z.to_owned())
                        .map(|id| ZkLoginPublicIdentifier {
                            iss: Some(id.iss().to_owned()),
                            address_seed: Some(id.address_seed().to_string()),
                        })
                        .unwrap_or_default(),
                )
            }
            PublicKey::ZkLoginV2(_) => MultisigMemberPublicKey::ZkLogin(Default::default()),
            PublicKey::MLDSA65(_) => MultisigMemberPublicKey::MlDsa65(MlDsa65PublicKey {
                bytes: Some(Base64(pk.as_ref().to_vec())),
            }),
            PublicKey::Secp384r1(_) => MultisigMemberPublicKey::Secp384r1(Secp384r1PublicKey {
                bytes: Some(Base64(pk.as_ref().to_vec())),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use shared_crypto::intent::Intent;
    use shared_crypto::intent::IntentMessage;
    use shared_crypto::intent::PersonalMessage;
    use sui_types::crypto::Signature;
    use sui_types::crypto::SignatureScheme as NativeSignatureScheme;
    use sui_types::crypto::SuiKeyPair;
    use sui_types::crypto::SuiSignature;
    use sui_types::multisig::MultiSigPublicKey;
    use sui_types::signature::GenericSignature;

    use crate::api::types::user_signature::simple_signature_to_scheme;

    use super::*;

    fn keypair(scheme: NativeSignatureScheme, secret: &[u8]) -> SuiKeyPair {
        let mut bytes = vec![scheme.flag()];
        bytes.extend_from_slice(secret);
        SuiKeyPair::from_bytes(&bytes).unwrap()
    }

    fn personal_message() -> IntentMessage<PersonalMessage> {
        IntentMessage::new(
            Intent::personal_message(),
            PersonalMessage {
                message: b"hello".to_vec(),
            },
        )
    }

    #[test]
    fn secp384r1_signature_renders() {
        let kp = keypair(NativeSignatureScheme::Secp384r1, &[7; 48]);
        let signature = Signature::new_secure(&personal_message(), &kp);

        let Some(SignatureScheme::Secp384r1(rendered)) = simple_signature_to_scheme(&signature)
        else {
            panic!("expected a Secp384r1 signature");
        };
        assert_eq!(
            rendered.signature,
            Some(Base64(signature.signature_bytes().to_vec()))
        );
        assert_eq!(
            rendered.public_key,
            Some(Base64(signature.public_key_bytes().to_vec()))
        );
    }

    /// Member signatures render in bitmap order, so a secp384r1 member keeps its position.
    #[test]
    fn secp384r1_multisig_member_renders() {
        let secp384r1 = keypair(NativeSignatureScheme::Secp384r1, &[7; 48]);
        let ed25519 = keypair(NativeSignatureScheme::ED25519, &[8; 32]);
        let committee = MultiSigPublicKey::new(
            vec![secp384r1.public(), ed25519.public()],
            vec![1, 1],
            /* threshold = */ 2,
        )
        .unwrap();
        let message = personal_message();
        let sign =
            |kp: &SuiKeyPair| GenericSignature::Signature(Signature::new_secure(&message, kp));
        let multisig =
            MultiSig::combine(vec![sign(&secp384r1), sign(&ed25519)], committee).unwrap();

        let rendered = MultisigSignature::from(&multisig);
        assert_eq!(rendered.bitmap, Some(0b11));

        let signatures = rendered.signatures.unwrap();
        let [
            SignatureScheme::Secp384r1(member),
            SignatureScheme::Ed25519(_),
        ] = signatures.as_slice()
        else {
            panic!("expected a Secp384r1 then an Ed25519 member signature");
        };
        let CompressedSignature::Secp384r1(compressed) = &multisig.get_sigs()[0] else {
            panic!("expected a compressed Secp384r1 signature");
        };
        assert_eq!(member.signature, Some(Base64(compressed.0.to_vec())));
        assert_eq!(member.public_key, None);

        let members = rendered.committee.unwrap().members.unwrap();
        let Some(MultisigMemberPublicKey::Secp384r1(public_key)) = &members[0].public_key else {
            panic!("expected a Secp384r1 committee member");
        };
        assert_eq!(
            public_key.bytes,
            Some(Base64(secp384r1.public().as_ref().to_vec()))
        );
    }
}
