// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use sui_tls::TlsOptions;

use crate::context::Context;

pub(crate) fn certificate_server_name(context: &Context) -> String {
    format!("consensus_epoch_{}", context.committee.epoch())
}

pub(crate) fn tls_options(context: &Context) -> TlsOptions {
    TlsOptions {
        pq_key_exchange: context.protocol_config.tls_pq_key_exchange(),
        ..Default::default()
    }
}
