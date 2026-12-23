// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use crate::error::Error;
use shared_crypto::intent::{Intent, IntentMessage, PersonalMessage};
use sui_rpc::Client;
use sui_rpc::proto::sui::rpc::v2::{Bcs, UserSignature, VerifySignatureRequest};
use sui_types::{
    base_types::SuiAddress,
    signature::{AuthenticatorTrait, GenericSignature, VerifyParams},
    signature_verification::VerifiedDigestCache,
};

/// Verify a personal message against a Sui address. A standalone zkLogin signature
/// or a zkLogin V2 signer in a multisig requires an RPC client.
pub async fn verify_personal_message_signature(
    signature: GenericSignature,
    message: &[u8],
    address: SuiAddress,
    client: Option<Client>,
) -> Result<(), Error> {
    if signature.is_zklogin()
        || matches!(&signature, GenericSignature::MultiSig(m) if m.has_zklogin_v2_sig())
    {
        let mut client = client.ok_or(Error::InvalidSignature)?;
        let message = Bcs::serialize(&message)?.with_name("PersonalMessage");
        let user_signature =
            UserSignature::default().with_bcs(Bcs::from(signature.as_ref().to_owned()));
        let res = client
            .signature_verification_client()
            .verify_signature(
                VerifySignatureRequest::default()
                    .with_address(address.to_string())
                    .with_message(message)
                    .with_signature(user_signature),
            )
            .await
            .map_err(|_| Error::InvalidSignature)?
            .into_inner();
        return res.is_valid().then_some(()).ok_or(Error::InvalidSignature);
    }

    let intent_msg = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage {
            message: message.to_vec(),
        },
    );
    signature
        .verify_claims(
            &intent_msg,
            address,
            &VerifyParams::default(),
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .map_err(|_| Error::InvalidSignature)
}
