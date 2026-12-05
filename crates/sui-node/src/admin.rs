// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::SuiNode;
use crate::db_shell::{handle_delete, handle_ls, handle_read};
use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{delete, get, post},
};
use base64::Engine;
use consensus_config::{ObserverAdmission, ObserverParameters, parse_observer_public_key};
use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::traits::ToFromBytes;
use humantime::parse_duration;
use mysten_network::Multiaddr;
use serde::Deserialize;
use std::sync::Arc;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    str::FromStr,
};
use sui_network::endpoint_manager::{AddressSource, EndpointId};
use sui_types::{
    base_types::{AuthorityName, ConciseableName},
    crypto::{NetworkPublicKey, RandomnessPartialSignature, RandomnessRound, RandomnessSignature},
    digests::TransactionDigest,
    error::SuiErrorKind,
    traffic_control::TrafficControlReconfigParams,
};
use telemetry_subscribers::TracingHandle;
use tokio::sync::oneshot;
use tracing::info;

// Example commands:
//
// Set buffer stake for current epoch 2 to 1500 basis points:
//
//   $ curl -X POST 'http://127.0.0.1:1337/set-override-buffer-stake?buffer_bps=1500&epoch=2'
//
// Clear buffer stake override for current epoch 2, use
// ProtocolConfig::buffer_stake_for_protocol_upgrade_bps:
//
//   $ curl -X POST 'http://127.0.0.1:1337/clear-override-buffer-stake?epoch=2'
//
// Vote to close epoch 2 early
//
//   $ curl -X POST 'http://127.0.0.1:1337/force-close-epoch?epoch=2'
//
// View current all capabilities from all authorities that have been received by this node:
//
//   $ curl 'http://127.0.0.1:1337/capabilities'
//
// View the node config (private keys will be masked):
//
//   $ curl 'http://127.0.0.1:1337/node-config'
//
// Set a time-limited tracing config. After the duration expires, tracing will be disabled
// automatically.
//
//   $ curl -X POST 'http://127.0.0.1:1337/enable-tracing?filter=info&duration=10s'
//
// Reset tracing to the TRACE_FILTER env var.
//
//   $ curl -X POST 'http://127.0.0.1:1337/reset-tracing'
//
// Get the node's randomness partial signatures for round 123.
//
//  $ curl 'http://127.0.0.1:1337/randomness-partial-sigs?round=123'
//
// Inject a randomness partial signature from another node, bypassing validity checks.
//
//  $ curl 'http://127.0.0.1:1337/randomness-inject-partial-sigs?authority_name=hexencodedname&round=123&sigs=base64encodedsigs'
//
// Inject a full signature from another node, bypassing validity checks.
//
//  $ curl 'http://127.0.0.1:1337/randomness-inject-full-sig?round=123&sigs=base64encodedsig'
//
// Get the estimated cost of a transaction
//
//  $ curl 'http://127.0.0.1:1337/get-tx-cost?tx=<tx_digest>'
// Reconfigure traffic control policy
//
//  $ curl 'http://127.0.0.1:1337/traffic-control?error_threshold=100&spam_threshold=100&dry_run=true'
//
// Update endpoint address(es) for a peer
//
//  $ curl -X POST 'http://127.0.0.1:1337/update-endpoint?endpoint_type=p2p&id=<hex_encoded_peer_id>&addresses=<multiaddr1>,<multiaddr2>'
//  $ curl -X POST 'http://127.0.0.1:1337/update-endpoint?endpoint_type=consensus&id=<hex_encoded_network_pubkey>&addresses=<multiaddr1>,<multiaddr2>'
//
// Dump the address prober's latest results (full addresses + per-address outcomes) as JSON.
//
//  $ curl 'http://127.0.0.1:1337/address-prober-report'
//
// Manage runtime observer admission. See ../docs/observer-allowlist.md for semantics.
//
//  $ curl 'http://127.0.0.1:1337/observer-allowlist'
//  $ curl -X POST 'http://127.0.0.1:1337/observer-allowlist?public_key=<hex_encoded_network_pubkey>'
//  $ curl -X DELETE 'http://127.0.0.1:1337/observer-allowlist?public_key=<hex_encoded_network_pubkey>'

const NO_TRACING_HANDLE: &str = "tracing handle not available";
const LOGGING_ROUTE: &str = "/logging";
const TRACING_ROUTE: &str = "/enable-tracing";
const TRACING_RESET_ROUTE: &str = "/reset-tracing";
const SET_BUFFER_STAKE_ROUTE: &str = "/set-override-buffer-stake";
const CLEAR_BUFFER_STAKE_ROUTE: &str = "/clear-override-buffer-stake";
const FORCE_CLOSE_EPOCH: &str = "/force-close-epoch";
const CAPABILITIES: &str = "/capabilities";
const NODE_CONFIG: &str = "/node-config";
const RANDOMNESS_PARTIAL_SIGS_ROUTE: &str = "/randomness-partial-sigs";
const RANDOMNESS_INJECT_PARTIAL_SIGS_ROUTE: &str = "/randomness-inject-partial-sigs";
const RANDOMNESS_INJECT_FULL_SIG_ROUTE: &str = "/randomness-inject-full-sig";
const GET_TX_COST_ROUTE: &str = "/get-tx-cost";
const DUMP_CONSENSUS_TX_COST_ESTIMATES_ROUTE: &str = "/dump-consensus-tx-cost-estimates";
const TRAFFIC_CONTROL: &str = "/traffic-control";
const UPDATE_ENDPOINT: &str = "/update-endpoint";
const ADDRESS_PROBER_REPORT: &str = "/address-prober-report";
const DB_SHELL_LS: &str = "/db-shell/ls";
const DB_SHELL_READ: &str = "/db-shell/read";
const DB_SHELL_DELETE: &str = "/db-shell/delete";
const BROADCAST_TX_DENY_CONFIG: &str = "/broadcast-transaction-deny-config";
const WITHDRAW_TX_DENY_CONFIG: &str = "/withdraw-transaction-deny-config";
const TX_DENY_CONFIG: &str = "/transaction-deny-config";
const OBSERVER_ALLOWLIST: &str = "/observer-allowlist";

pub(crate) struct AppState {
    pub(crate) node: Arc<SuiNode>,
    pub(crate) tracing_handle: Option<TracingHandle>,
}

pub async fn run_admin_server(
    node: Arc<SuiNode>,
    port: u16,
    tracing_handle: Option<TracingHandle>,
) {
    let filter = tracing_handle
        .as_ref()
        .and_then(|h| h.get_log().ok())
        .unwrap_or_else(|| NO_TRACING_HANDLE.to_string());

    let app_state = AppState {
        node,
        tracing_handle,
    };
    let observer_parameters = app_state
        .node
        .config
        .consensus_config
        .as_ref()
        .and_then(|config| config.parameters.as_ref())
        .map(|parameters| parameters.observer.clone());

    let app = Router::new()
        .merge(observer_allowlist_router(observer_parameters))
        .route(LOGGING_ROUTE, get(get_filter))
        .route(CAPABILITIES, get(capabilities))
        .route(NODE_CONFIG, get(node_config))
        .route(LOGGING_ROUTE, post(set_filter))
        .route(
            SET_BUFFER_STAKE_ROUTE,
            post(set_override_protocol_upgrade_buffer_stake),
        )
        .route(
            CLEAR_BUFFER_STAKE_ROUTE,
            post(clear_override_protocol_upgrade_buffer_stake),
        )
        .route(FORCE_CLOSE_EPOCH, post(force_close_epoch))
        .route(TRACING_ROUTE, post(enable_tracing))
        .route(TRACING_RESET_ROUTE, post(reset_tracing))
        .route(RANDOMNESS_PARTIAL_SIGS_ROUTE, get(randomness_partial_sigs))
        .route(
            RANDOMNESS_INJECT_PARTIAL_SIGS_ROUTE,
            post(randomness_inject_partial_sigs),
        )
        .route(
            RANDOMNESS_INJECT_FULL_SIG_ROUTE,
            post(randomness_inject_full_sig),
        )
        .route(GET_TX_COST_ROUTE, get(get_tx_cost))
        .route(
            DUMP_CONSENSUS_TX_COST_ESTIMATES_ROUTE,
            get(dump_consensus_tx_cost_estimates),
        )
        .route(TRAFFIC_CONTROL, post(traffic_control))
        .route(UPDATE_ENDPOINT, post(update_endpoint))
        .route(ADDRESS_PROBER_REPORT, get(address_prober_report))
        .route(DB_SHELL_LS, get(handle_ls))
        .route(DB_SHELL_READ, get(handle_read))
        .route(DB_SHELL_DELETE, delete(handle_delete))
        .route(
            BROADCAST_TX_DENY_CONFIG,
            post(broadcast_transaction_deny_config),
        )
        .route(
            WITHDRAW_TX_DENY_CONFIG,
            post(withdraw_transaction_deny_config),
        )
        .route(TX_DENY_CONFIG, get(transaction_deny_config_dump))
        .with_state(Arc::new(app_state));

    let socket_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    info!(
        filter =% filter,
        address =% socket_address,
        "starting admin server"
    );

    let listener = tokio::net::TcpListener::bind(&socket_address)
        .await
        .unwrap();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .unwrap();
}

fn observer_allowlist_router<S: Clone + Send + Sync + 'static>(
    parameters: Option<ObserverParameters>,
) -> Router<S> {
    Router::new()
        .route(
            OBSERVER_ALLOWLIST,
            get(list_observer_allowlist)
                .post(add_observer_key)
                .delete(remove_observer_key),
        )
        .with_state(parameters.filter(ObserverParameters::is_server_enabled))
}

#[derive(Deserialize)]
struct ObserverKey {
    public_key: String,
}

const OBSERVER_DISABLED: &str = "observer serving is not enabled\n";

async fn list_observer_allowlist(
    State(parameters): State<Option<ObserverParameters>>,
) -> (StatusCode, String) {
    let Some(parameters) = parameters else {
        return (StatusCode::SERVICE_UNAVAILABLE, OBSERVER_DISABLED.into());
    };
    let (mode, keys) = match parameters.runtime_allowlist().snapshot() {
        ObserverAdmission::AllowAll => ("allow_all", Vec::new()),
        ObserverAdmission::Restricted(keys) => (
            "restricted",
            keys.iter()
                .map(|key| Hex::encode(key.to_bytes()))
                .collect::<Vec<_>>(),
        ),
    };
    (
        StatusCode::OK,
        format!("{}\n", serde_json::json!({ "mode": mode, "keys": keys })),
    )
}

async fn add_observer_key(
    State(parameters): State<Option<ObserverParameters>>,
    Query(key): Query<ObserverKey>,
) -> (StatusCode, String) {
    mutate_observer_allowlist(parameters, key, true)
}

async fn remove_observer_key(
    State(parameters): State<Option<ObserverParameters>>,
    Query(key): Query<ObserverKey>,
) -> (StatusCode, String) {
    mutate_observer_allowlist(parameters, key, false)
}

fn mutate_observer_allowlist(
    parameters: Option<ObserverParameters>,
    key: ObserverKey,
    add: bool,
) -> (StatusCode, String) {
    let Some(parameters) = parameters else {
        return (StatusCode::SERVICE_UNAVAILABLE, OBSERVER_DISABLED.into());
    };
    let key = match parse_observer_public_key(&key.public_key) {
        Ok(key) => key,
        Err(err) => return (StatusCode::BAD_REQUEST, format!("{err}\n")),
    };
    if add {
        parameters.runtime_allowlist().add(key);
    } else {
        parameters.runtime_allowlist().remove(&key);
    }
    (StatusCode::OK, "observer allowlist updated\n".into())
}

#[derive(Deserialize)]
struct EnableTracing {
    // These params change the filter, and reset it after the duration expires.
    filter: Option<String>,
    duration: Option<String>,

    // Change the trace output file (if file output was enabled at program start)
    trace_file: Option<String>,

    // Change the tracing sample rate
    sample_rate: Option<f64>,
}

async fn enable_tracing(
    State(state): State<Arc<AppState>>,
    query: Query<EnableTracing>,
) -> (StatusCode, String) {
    let Some(tracing_handle) = &state.tracing_handle else {
        return (StatusCode::UNPROCESSABLE_ENTITY, NO_TRACING_HANDLE.into());
    };

    let Query(EnableTracing {
        filter,
        duration,
        trace_file,
        sample_rate,
    }) = query;

    let mut response = Vec::new();

    if let Some(sample_rate) = sample_rate {
        tracing_handle.update_sampling_rate(sample_rate);
        response.push(format!("sample rate set to {:?}", sample_rate));
    }

    if let Some(trace_file) = trace_file {
        if let Err(err) = tracing_handle.update_trace_file(&trace_file) {
            response.push(format!("can't update trace file: {:?}", err));
            return (StatusCode::BAD_REQUEST, response.join("\n"));
        } else {
            response.push(format!("trace file set to {:?}", trace_file));
        }
    }

    let Some(filter) = filter else {
        return (StatusCode::OK, response.join("\n"));
    };

    // Duration is required if filter is set
    let Some(duration) = duration else {
        response.push("can't update filter: missing duration".into());
        return (StatusCode::BAD_REQUEST, response.join("\n"));
    };

    let Ok(duration) = parse_duration(&duration) else {
        response.push("can't update filter: invalid duration".into());
        return (StatusCode::BAD_REQUEST, response.join("\n"));
    };

    match tracing_handle.update_trace_filter(&filter, duration) {
        Ok(()) => {
            response.push(format!("filter set to {:?}", filter));
            response.push(format!("filter will be reset after {:?}", duration));
            (StatusCode::OK, response.join("\n"))
        }
        Err(err) => {
            response.push(format!("can't update filter: {:?}", err));
            (StatusCode::BAD_REQUEST, response.join("\n"))
        }
    }
}

async fn reset_tracing(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    let Some(tracing_handle) = &state.tracing_handle else {
        return (StatusCode::UNPROCESSABLE_ENTITY, NO_TRACING_HANDLE.into());
    };
    tracing_handle.reset_trace();
    (
        StatusCode::OK,
        "tracing filter reset to TRACE_FILTER env var".into(),
    )
}

async fn get_filter(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    let Some(tracing_handle) = &state.tracing_handle else {
        return (StatusCode::UNPROCESSABLE_ENTITY, NO_TRACING_HANDLE.into());
    };
    match tracing_handle.get_log() {
        Ok(filter) => (StatusCode::OK, filter),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn set_filter(
    State(state): State<Arc<AppState>>,
    new_filter: String,
) -> (StatusCode, String) {
    let Some(tracing_handle) = &state.tracing_handle else {
        return (StatusCode::UNPROCESSABLE_ENTITY, NO_TRACING_HANDLE.into());
    };
    match tracing_handle.update_log(&new_filter) {
        Ok(()) => {
            info!(filter =% new_filter, "Log filter updated");
            (StatusCode::OK, "".into())
        }
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn capabilities(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    let epoch_store = state.node.state().load_epoch_store_one_call_per_task();

    let capabilities = epoch_store.get_capabilities_v2();
    let mut output = String::new();
    for capability in capabilities.unwrap_or_default() {
        output.push_str(&format!("{:?}\n", capability));
    }

    (StatusCode::OK, output)
}

async fn node_config(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    let node_config = &state.node.config;

    // Note private keys will be masked
    (StatusCode::OK, format!("{:#?}\n", node_config))
}

#[derive(Deserialize)]
struct Epoch {
    epoch: u64,
}

async fn clear_override_protocol_upgrade_buffer_stake(
    State(state): State<Arc<AppState>>,
    epoch: Query<Epoch>,
) -> (StatusCode, String) {
    let Query(Epoch { epoch }) = epoch;

    match state
        .node
        .clear_override_protocol_upgrade_buffer_stake(epoch)
    {
        Ok(()) => (
            StatusCode::OK,
            "protocol upgrade buffer stake cleared\n".to_string(),
        ),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize)]
struct SetBufferStake {
    buffer_bps: u64,
    epoch: u64,
}

async fn set_override_protocol_upgrade_buffer_stake(
    State(state): State<Arc<AppState>>,
    buffer_state: Query<SetBufferStake>,
) -> (StatusCode, String) {
    let Query(SetBufferStake { buffer_bps, epoch }) = buffer_state;

    match state
        .node
        .set_override_protocol_upgrade_buffer_stake(epoch, buffer_bps)
    {
        Ok(()) => (
            StatusCode::OK,
            format!("protocol upgrade buffer stake set to '{}'\n", buffer_bps),
        ),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn force_close_epoch(
    State(state): State<Arc<AppState>>,
    epoch: Query<Epoch>,
) -> (StatusCode, String) {
    let Query(Epoch {
        epoch: expected_epoch,
    }) = epoch;
    let epoch_store = state.node.state().load_epoch_store_one_call_per_task();
    let actual_epoch = epoch_store.epoch();
    if actual_epoch != expected_epoch {
        let err = SuiErrorKind::WrongEpoch {
            expected_epoch,
            actual_epoch,
        };
        return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }

    match state.node.close_epoch(&epoch_store).await {
        Ok(()) => (
            StatusCode::OK,
            "close_epoch() called successfully\n".to_string(),
        ),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize)]
struct Round {
    round: u64,
}

async fn randomness_partial_sigs(
    State(state): State<Arc<AppState>>,
    round: Query<Round>,
) -> (StatusCode, String) {
    let Query(Round { round }) = round;

    let (tx, rx) = oneshot::channel();
    state
        .node
        .randomness_handle()
        .admin_get_partial_signatures(RandomnessRound(round), tx);

    let sigs = match rx.await {
        Ok(sigs) => sigs,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let output = format!(
        "{}\n",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sigs)
    );

    (StatusCode::OK, output)
}

#[derive(Deserialize)]
struct PartialSigsToInject {
    hex_authority_name: String,
    round: u64,
    base64_sigs: String,
}

async fn randomness_inject_partial_sigs(
    State(state): State<Arc<AppState>>,
    args: Query<PartialSigsToInject>,
) -> (StatusCode, String) {
    let Query(PartialSigsToInject {
        hex_authority_name,
        round,
        base64_sigs,
    }) = args;

    let authority_name = match AuthorityName::from_str(hex_authority_name.as_str()) {
        Ok(authority_name) => authority_name,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()),
    };

    let sigs: Vec<u8> = match base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(base64_sigs) {
        Ok(sigs) => sigs,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()),
    };

    let sigs: Vec<RandomnessPartialSignature> = match bcs::from_bytes(&sigs) {
        Ok(sigs) => sigs,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()),
    };

    let (tx_result, rx_result) = oneshot::channel();
    state
        .node
        .randomness_handle()
        .admin_inject_partial_signatures(authority_name, RandomnessRound(round), sigs, tx_result);

    match rx_result.await {
        Ok(Ok(())) => (StatusCode::OK, "partial signatures injected\n".to_string()),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct FullSigToInject {
    round: u64,
    base64_sig: String,
}

async fn randomness_inject_full_sig(
    State(state): State<Arc<AppState>>,
    args: Query<FullSigToInject>,
) -> (StatusCode, String) {
    let Query(FullSigToInject { round, base64_sig }) = args;

    let sig: Vec<u8> = match base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(base64_sig) {
        Ok(sig) => sig,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()),
    };

    let sig: RandomnessSignature = match bcs::from_bytes(&sig) {
        Ok(sig) => sig,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()),
    };

    let (tx_result, rx_result) = oneshot::channel();
    state.node.randomness_handle().admin_inject_full_signature(
        RandomnessRound(round),
        sig,
        tx_result,
    );

    match rx_result.await {
        Ok(Ok(())) => (StatusCode::OK, "full signature injected\n".to_string()),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct GetTxCost {
    tx_digest: String,
}

async fn get_tx_cost(
    State(state): State<Arc<AppState>>,
    args: Query<GetTxCost>,
) -> (StatusCode, String) {
    let Query(GetTxCost { tx_digest }) = args;
    let tx_digest = TransactionDigest::from_str(tx_digest.as_str()).unwrap();

    let Some(transaction) = state
        .node
        .state()
        .get_transaction_cache_reader()
        .get_transaction_block(&tx_digest)
    else {
        return (StatusCode::BAD_REQUEST, "Transaction not found".to_string());
    };

    let Some(cost) = state
        .node
        .state()
        .load_epoch_store_one_call_per_task()
        .get_estimated_tx_cost(transaction.transaction_data())
        .await
    else {
        return (StatusCode::BAD_REQUEST, "No estimate available".to_string());
    };

    (StatusCode::OK, cost.to_string())
}

async fn dump_consensus_tx_cost_estimates(
    State(state): State<Arc<AppState>>,
) -> (StatusCode, String) {
    let epoch_store = state.node.state().load_epoch_store_one_call_per_task();
    let estimates = epoch_store.get_consensus_tx_cost_estimates().await;
    (StatusCode::OK, format!("{:#?}", estimates))
}

async fn traffic_control(
    State(state): State<Arc<AppState>>,
    args: Query<TrafficControlReconfigParams>,
) -> (StatusCode, String) {
    let Query(params) = args;
    match state.node.state().reconfigure_traffic_control(params).await {
        Ok(updated_state) => (
            StatusCode::OK,
            format!(
                "Traffic control configured with:\n\
                 Error threshold: {:?}\n\
                 Spam threshold: {:?}\n\
                 Dry run: {:?}\n",
                updated_state.error_threshold, updated_state.spam_threshold, updated_state.dry_run
            ),
        ),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize)]
struct UpdateEndpointArgs {
    endpoint_type: String,
    id: String,
    addresses: String,
}

async fn update_endpoint(
    State(state): State<Arc<AppState>>,
    args: Query<UpdateEndpointArgs>,
) -> (StatusCode, String) {
    let Query(UpdateEndpointArgs {
        endpoint_type,
        id,
        addresses,
    }) = args;

    let endpoint_id = match endpoint_type.as_str() {
        "p2p" => {
            let peer_id_bytes = match Hex::decode(&id) {
                Ok(bytes) => bytes,
                Err(err) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        format!("Invalid id hex encoding: {err}"),
                    );
                }
            };

            let peer_id_bytes: [u8; 32] = match peer_id_bytes.try_into() {
                Ok(bytes) => bytes,
                Err(_) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        "p2p id must be 32 bytes".to_string(),
                    );
                }
            };

            EndpointId::P2p(anemo::PeerId(peer_id_bytes))
        }
        "consensus" => {
            let network_pubkey_bytes = match Hex::decode(&id) {
                Ok(bytes) => bytes,
                Err(err) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        format!("Invalid id hex encoding: {err}"),
                    );
                }
            };

            let network_pubkey = match NetworkPublicKey::from_bytes(&network_pubkey_bytes) {
                Ok(key) => key,
                Err(err) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        format!("Invalid network public key: {err:?}"),
                    );
                }
            };

            EndpointId::Consensus(network_pubkey)
        }
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                format!("Unknown endpoint_type: {endpoint_type}"),
            );
        }
    };

    let mut parsed_addresses = Vec::new();
    for addr_str in addresses.split(',') {
        let addr_str = addr_str.trim();
        if addr_str.is_empty() {
            continue;
        }
        match addr_str.parse::<Multiaddr>() {
            Ok(addr) => parsed_addresses.push(addr),
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("Invalid address '{addr_str}': {err}"),
                );
            }
        }
    }

    if let Err(e) = state.node.endpoint_manager().update_endpoint(
        endpoint_id,
        AddressSource::Admin,
        parsed_addresses.clone(),
    ) {
        return (StatusCode::BAD_REQUEST, e.to_string());
    }

    (
        StatusCode::OK,
        format!(
            "Endpoint updated for {endpoint_type} endpoint {id} with {} address(es)\n",
            parsed_addresses.len(),
        ),
    )
}

async fn submit_transaction_deny_config_update(
    state: &Arc<AppState>,
    rules: Option<sui_types::transaction_deny_rules::TransactionDenyRules>,
) -> (StatusCode, String) {
    let authority_state = state.node.state();
    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    if !epoch_store
        .protocol_config()
        .share_transaction_deny_config_in_consensus()
    {
        return (
            StatusCode::PRECONDITION_FAILED,
            "share_transaction_deny_config_in_consensus protocol flag is not enabled\n".to_string(),
        );
    }

    let consensus_adapter = match state.node.consensus_adapter().await {
        Some(adapter) => adapter,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "validator components not running; consensus adapter unavailable\n".to_string(),
            );
        }
    };

    match authority_state
        .transaction_deny_config_manager()
        .submit_broadcast(rules, &consensus_adapter, &epoch_store)
    {
        Ok(generation) => (
            StatusCode::OK,
            format!("UpdateTransactionDenyConfig submitted at generation {generation}\n"),
        ),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}\n")),
    }
}

async fn broadcast_transaction_deny_config(
    State(state): State<Arc<AppState>>,
) -> (StatusCode, String) {
    let local_rules = state
        .node
        .state()
        .local_transaction_deny_config()
        .rules()
        .clone();
    submit_transaction_deny_config_update(&state, Some(local_rules)).await
}

async fn withdraw_transaction_deny_config(
    State(state): State<Arc<AppState>>,
) -> (StatusCode, String) {
    submit_transaction_deny_config_update(&state, None).await
}

async fn transaction_deny_config_dump(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    use serde_json::json;

    let authority_state = state.node.state();
    let manager = authority_state.transaction_deny_config_manager();
    let local = manager.local();
    let effective = manager.effective_config().load();
    let peers = manager.peer_configs_snapshot();
    let evaluation = manager.evaluate_status();

    let peer_dump: serde_json::Map<String, serde_json::Value> = peers
        .iter()
        .map(|(authority, msg)| {
            let key = format!("{}", authority.concise());
            let value = json!({
                "generation": msg.generation(),
                "rules": msg.rules(),
            });
            (key, value)
        })
        .collect();

    let prelisted_dump: Vec<serde_json::Value> = evaluation
        .prelisted
        .iter()
        .map(|status| {
            json!({
                "name": status.name,
                "stake_threshold_percent": status.stake_threshold_percent,
                "eligible_stake": status.eligible_stake,
                "voted_stake": status.voted_stake,
                "voters": status
                    .voters
                    .iter()
                    .map(|v| format!("{}", v.concise()))
                    .collect::<Vec<_>>(),
                "active": status.active,
            })
        })
        .collect();

    let defaults_dump: Vec<serde_json::Value> = evaluation
        .defaults
        .iter()
        .map(|d| {
            json!({
                "name": d.name,
                "element_kinds": d.element_kinds,
                "stake_threshold_percent": d.stake_threshold_percent,
                "eligible_stake": d.eligible_stake,
                "applied_elements": d.applied_elements,
            })
        })
        .collect();

    let body = json!({
        "local": {
            "rules": local.rules(),
            "has_dynamic_transaction_checks": local.has_dynamic_transaction_checks(),
        },
        "peers": peer_dump,
        "effective": {
            "rules": effective.rules(),
            "has_dynamic_transaction_checks": effective.has_dynamic_transaction_checks(),
        },
        "voting": {
            "prelisted": prelisted_dump,
            "defaults": defaults_dump,
        },
    });

    match serde_json::to_string_pretty(&body) {
        Ok(s) => (StatusCode::OK, format!("{s}\n")),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}\n")),
    }
}

async fn address_prober_report(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    let Some(report) = state.node.address_prober_report().await else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "address prober is not running (node is not a validator, or the prober is disabled)\n"
                .to_string(),
        );
    };
    match serde_json::to_string_pretty(&report) {
        Ok(json) => (StatusCode::OK, format!("{json}\n")),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[cfg(test)]
mod observer_allowlist_tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    async fn request(app: Router, method: &str, query: &str) -> (StatusCode, serde_json::Value) {
        let builder = Request::builder()
            .method(method)
            .uri(format!("{OBSERVER_ALLOWLIST}{query}"));
        let response = app
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn observer_allowlist_http_operations() {
        let parameters = ObserverParameters {
            server_port: Some(0),
            ..Default::default()
        };
        let app = observer_allowlist_router(Some(parameters.clone()));
        let (_, initial) = request(app.clone(), "GET", "").await;
        assert_eq!(
            initial,
            serde_json::json!({"mode": "allow_all", "keys": []})
        );
        for method in ["POST", "DELETE"] {
            assert_eq!(
                request(app.clone(), method, "?public_key=invalid").await.0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(request(app.clone(), "GET", "").await.1, initial);
        }
        // Use the canonical Ed25519 basepoint as a valid public key.
        let key = format!("58{}", "66".repeat(31));
        let query = format!("?public_key={key}");
        for method in ["POST", "POST"] {
            assert_eq!(request(app.clone(), method, &query).await.0, StatusCode::OK);
        }
        let (_, listed) = request(app.clone(), "GET", "").await;
        assert_eq!(
            listed,
            serde_json::json!({"mode": "restricted", "keys": [key]})
        );
        for method in ["POST", "DELETE"] {
            for invalid in ["?public_key=xyz", "?public_key=abcd", ""] {
                assert_eq!(
                    request(app.clone(), method, invalid).await.0,
                    StatusCode::BAD_REQUEST
                );
                assert_eq!(request(app.clone(), "GET", "").await.1, listed);
            }
        }
        for method in ["DELETE", "DELETE"] {
            assert_eq!(request(app.clone(), method, &query).await.0, StatusCode::OK);
        }
        assert_eq!(
            request(app.clone(), "GET", "").await.1,
            serde_json::json!({"mode": "restricted", "keys": []})
        );
        // A new router (as when admin serving is rebuilt) still sees the shared state.
        assert_eq!(
            request(observer_allowlist_router(Some(parameters)), "GET", "")
                .await
                .1,
            serde_json::json!({"mode": "restricted", "keys": []})
        );
    }

    #[tokio::test]
    async fn observer_allowlist_http_disabled() {
        for params in [None, Some(ObserverParameters::default())] {
            let app = observer_allowlist_router(params);
            for method in ["GET", "POST", "DELETE"] {
                assert_eq!(
                    request(app.clone(), method, "?public_key=abcd").await.0,
                    StatusCode::SERVICE_UNAVAILABLE
                );
            }
        }
    }
}
