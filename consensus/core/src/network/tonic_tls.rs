// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use consensus_config::{NetworkKeyPair, PqNetworkKey};
use sui_tls::{AuthPrivateKey, TlsOptions};

use crate::context::Context;

pub(crate) fn certificate_server_name(context: &Context) -> String {
    format!("consensus_epoch_{}", context.committee.epoch())
}

pub(crate) fn tls_options(context: &Context, network_keypair: &NetworkKeyPair) -> TlsOptions {
    TlsOptions {
        pq_key_exchange: context.protocol_config.tls_pq_key_exchange(),
        auth_keys: context.protocol_config.tls_pq_auth(),
        auth_private_key: network_keypair.pq_key().map(|pq_key| match pq_key {
            PqNetworkKey::MlDsa44(seed) => AuthPrivateKey::MlDsa44(*seed),
        }),
    }
}
