// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use consensus_config::{AuthorityIndex, NetworkKeyPair, PqNetworkKey, PqNetworkPublicKey};
use sui_tls::{AuthPrivateKey, AuthPublicKey, TlsOptions};

use crate::context::Context;

pub(crate) fn certificate_server_name(context: &Context) -> String {
    format!("consensus_epoch_{}", context.committee.epoch())
}

pub(crate) fn tls_options(context: &Context, network_keypair: &NetworkKeyPair) -> TlsOptions {
    let auth_private_key = network_keypair.pq_key().map(|pq_key| match pq_key {
        PqNetworkKey::MlDsa44(seed) => AuthPrivateKey::MlDsa44(*seed),
    });
    TlsOptions {
        auth_keys: context.protocol_config.tls_pq_auth(),
        auth_keys_only: false,
        // Shown only while it's the key on record for us: a peer refuses the cert of a key it
        // has no record of.
        auth_private_key: auth_private_key
            .filter(|key| Some(key.public_key()) == auth_public_key(context, context.own_index)),
    }
}

/// For a connection with a validator. With `tls_pq_auth_only` it only gets in on the cert of
/// its key on record. Observers have no record, so they keep `tls_options`.
pub(crate) fn validator_tls_options(
    context: &Context,
    network_keypair: &NetworkKeyPair,
) -> TlsOptions {
    TlsOptions {
        auth_keys_only: context.protocol_config.tls_pq_auth_only(),
        ..tls_options(context, network_keypair)
    }
}

/// The post-quantum network key on record for `authority`, if any.
pub(crate) fn auth_public_key(
    context: &Context,
    authority: AuthorityIndex,
) -> Option<AuthPublicKey> {
    // An observer's own index is not in the committee.
    if !context.committee.is_valid_index(authority) {
        return None;
    }
    let key = context
        .committee
        .authority(authority)
        .pq_network_key
        .as_ref()?;
    Some(match key {
        PqNetworkPublicKey::MlDsa44(key) => AuthPublicKey::MlDsa44(key.clone()),
    })
}
