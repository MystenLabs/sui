// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::rpc::transfer_coin;
use crate::rpc::v2::RpcStatusExt;
use prost::bytes::Bytes;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use sui_config::local_ip_utils;
use sui_macros::sim_test;
use sui_rpc::Client;
use sui_rpc::field::FieldMask;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::proto::sui::rpc::v2;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsRequest;
use sui_rpc::proto::sui::rpc::v2::ledger_service_client::LedgerServiceClient;
use sui_rpc::proto::sui::rpc::v2::subscription_service_client::SubscriptionServiceClient;
use sui_rpc_api::ledger_history::cursor::CursorKind;
use sui_rpc_api::ledger_history::cursor::CursorToken;
use sui_types::base_types::ObjectRef;
use sui_types::base_types::SuiAddress;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::transaction::TransactionData;
use test_cluster::TestCluster;
use test_cluster::TestClusterBuilder;
use tokio_stream::StreamExt;
use tonic::Streaming;
use tonic::codec::CompressionEncoding;
use tonic::transport::Channel;

#[sim_test]
async fn subscribe_checkpoint() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;

    let _transaction_digest = transfer_coin(&test_cluster.wallet).await;

    let mut client = SubscriptionServiceClient::connect(test_cluster.rpc_url().to_owned())
        .await
        .unwrap();

    let mut request = SubscribeCheckpointsRequest::default();
    request.read_mask = Some(FieldMask::from_str("sequence_number"));

    let mut stream = client
        .subscribe_checkpoints(request)
        .await
        .unwrap()
        .into_inner();

    let mut count = 0;
    let mut last = None;
    while let Some(item) = stream.next().await {
        let checkpoint = item.unwrap();
        let cursor = checkpoint.cursor.unwrap();
        assert_eq!(
            cursor,
            checkpoint.checkpoint.unwrap().sequence_number.unwrap()
        );
        println!("checkpoint: {cursor}");

        if let Some(last) = last {
            assert_eq!(last, cursor - 1);
        }
        last = Some(cursor);

        // Subscribe for 50 checkponts to ensure the subscription system works
        count += 1;
        if count > 50 {
            break;
        }
    }

    assert!(count >= 50);
}

/// The server zstd-compresses `SubscribeCheckpoints`, `SubscribeTransactions`
/// and `SubscribeEvents` frames only for clients that advertise zstd in
/// `grpc-accept-encoding`. A client that advertises zstd and one that does not
/// decode the same checkpoint, transaction and event to equal messages.
#[sim_test]
async fn subscriptions_compress_only_for_clients_accepting_zstd() {
    let cluster = subscription_cluster().await;
    let sender = cluster.get_address_0();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/rpc/data/ledger_history/event/emit_test_event");
    let (pkg, _) = super::publish_package(&cluster, sender, path).await;
    let module = format!("{}::emit_test_event", pkg.to_canonical_string(true));

    struct Subscriptions {
        checkpoints: Streaming<v2::SubscribeCheckpointsResponse>,
        transactions: Streaming<v2::SubscribeTransactionsResponse>,
        events: Streaming<v2::SubscribeEventsResponse>,
    }

    fn response_encoding<T>(response: &tonic::Response<T>) -> Option<&str> {
        response
            .metadata()
            .get("grpc-encoding")
            .map(|value| value.to_str().unwrap())
    }

    async fn subscribe(
        cluster: &TestCluster,
        accept_zstd: bool,
        sender: SuiAddress,
        module: &str,
    ) -> Subscriptions {
        let mut client = alpha_subscription_client(cluster).await;
        if accept_zstd {
            client = client.accept_compressed(CompressionEncoding::Zstd);
        }
        let expected_encoding = accept_zstd.then_some("zstd");

        let mut request = SubscribeCheckpointsRequest::default();
        request.read_mask = Some(FieldMask::from_paths([
            "sequence_number",
            "digest",
            "summary.bcs",
            "contents.bcs",
            "transactions.digest",
            "transactions.effects.bcs",
            "transactions.events.events.json",
        ]));
        let checkpoints = client.subscribe_checkpoints(request).await.unwrap();
        assert_eq!(
            response_encoding(&checkpoints),
            expected_encoding,
            "SubscribeCheckpoints"
        );

        let mut request = v2::SubscribeTransactionsRequest::default();
        request.read_mask = Some(FieldMask::from_paths([
            "digest",
            "transaction.bcs",
            "effects.bcs",
            "events.events.event_type",
            "events.events.json",
            "balance_changes",
        ]));
        request.filter = Some(sender_tx_filter(sender, false));
        let transactions = client.subscribe_transactions(request).await.unwrap();
        assert_eq!(
            response_encoding(&transactions),
            expected_encoding,
            "SubscribeTransactions"
        );

        let mut request = v2::SubscribeEventsRequest::default();
        request.read_mask = Some(FieldMask::from_paths([
            "checkpoint",
            "transaction_digest",
            "event_index",
            "event_type",
            "json",
        ]));
        request.filter = Some(emit_module_event_filter(module));
        let events = client.subscribe_events(request).await.unwrap();
        assert_eq!(
            response_encoding(&events),
            expected_encoding,
            "SubscribeEvents"
        );

        Subscriptions {
            checkpoints: checkpoints.into_inner(),
            transactions: transactions.into_inner(),
            events: events.into_inner(),
        }
    }

    async fn next_matching<T, P>(
        stream: &mut Streaming<T>,
        mut select: impl FnMut(T) -> Option<P>,
    ) -> P {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let frame = stream
                    .next()
                    .await
                    .expect("subscription should remain open")
                    .unwrap();
                if let Some(payload) = select(frame) {
                    return payload;
                }
            }
        })
        .await
        .expect("matching item should arrive on the subscription")
    }

    let mut compressed = subscribe(&cluster, true, sender, &module).await;
    let mut plain = subscribe(&cluster, false, sender, &module).await;

    let mut builder = ProgrammableTransactionBuilder::new();
    builder.programmable_move_call(
        pkg,
        move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
        move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
        vec![],
        vec![],
    );
    let tx = execute_programmable(&cluster, sender, builder).await;
    let expected_digest = tx.digest().to_owned();
    let expected_checkpoint = tx.checkpoint.expect("executed tx has a checkpoint");

    let mut payloads = Vec::new();
    for subscriptions in [&mut compressed, &mut plain] {
        let checkpoint = next_matching(&mut subscriptions.checkpoints, |frame| {
            frame
                .checkpoint
                .filter(|checkpoint| checkpoint.sequence_number == Some(expected_checkpoint))
        })
        .await;
        let transaction = next_matching(&mut subscriptions.transactions, |frame| {
            frame
                .transaction
                .filter(|transaction| transaction.digest.as_deref() == Some(&*expected_digest))
        })
        .await;
        let event = next_matching(&mut subscriptions.events, |frame| {
            frame
                .event
                .filter(|event| event.transaction_digest.as_deref() == Some(&*expected_digest))
        })
        .await;

        // Guard against an equality where both sides are trivially empty.
        assert!(checkpoint.summary.as_ref().unwrap().bcs.is_some());
        assert!(transaction.effects.as_ref().unwrap().bcs.is_some());
        assert!(event.json.is_some());

        payloads.push((checkpoint, transaction, event));
    }
    assert_eq!(payloads[0], payloads[1]);
}

const DEFAULT_GAS_BUDGET: u64 = 5_000_000_000;

/// A cluster with ledger-history indexing on (so subscription cursors can be
/// replayed via the List APIs) and a tight watermark interval so sparse
/// subscriptions tick quickly.
async fn subscription_cluster() -> TestCluster {
    TestClusterBuilder::new()
        .with_num_validators(1)
        .disable_fullnode_pruning()
        .with_rpc_config(sui_config::RpcConfig {
            enable_indexing: Some(true),
            subscription_watermark_interval: Some(2),
            ..Default::default()
        })
        .build()
        .await
}

async fn alpha_subscription_client(cluster: &TestCluster) -> SubscriptionServiceClient<Channel> {
    SubscriptionServiceClient::connect(cluster.rpc_url().to_owned())
        .await
        .unwrap()
}

fn sender_tx_filter(address: SuiAddress, negated: bool) -> v2::TransactionFilter {
    let mut sender = v2::SenderFilter::default();
    sender.address = Some(address.to_string());
    let mut literal = v2::TransactionLiteral::default();
    literal.predicate = Some(v2::transaction_literal::Predicate::Sender(sender));
    literal.negated = negated;
    let mut term = v2::TransactionTerm::default();
    term.literals = vec![literal];
    let mut filter = v2::TransactionFilter::default();
    filter.terms = vec![term];
    filter
}

fn emit_module_event_filter(module: &str) -> v2::EventFilter {
    let mut emit_module = v2::EmitModuleFilter::default();
    emit_module.module = Some(module.to_owned());
    let mut literal = v2::EventLiteral::default();
    literal.predicate = Some(v2::event_literal::Predicate::EmitModule(emit_module));
    let mut term = v2::EventTerm::default();
    term.literals = vec![literal];
    let mut filter = v2::EventFilter::default();
    filter.terms = vec![term];
    filter
}

async fn gas_object(cluster: &TestCluster, sender: SuiAddress) -> ObjectRef {
    cluster
        .wallet
        .get_one_gas_object_owned_by_address(sender)
        .await
        .unwrap()
        .expect("sender should have a gas object")
}

/// Execute a PTB and wait for its checkpoint, so `tx.checkpoint` is
/// populated and the rpc index has committed it.
async fn execute_programmable(
    cluster: &TestCluster,
    sender: SuiAddress,
    builder: ProgrammableTransactionBuilder,
) -> ExecutedTransaction {
    let gas = gas_object(cluster, sender).await;
    let gas_price = cluster.wallet.get_reference_gas_price().await.unwrap();
    let data = TransactionData::new_programmable(
        sender,
        vec![gas],
        builder.finish(),
        DEFAULT_GAS_BUDGET,
        gas_price,
    );
    let transaction = cluster.wallet.sign_transaction(&data).await;
    let mut client = Client::new(cluster.rpc_url().to_owned()).unwrap();
    super::execute_transaction(&mut client, &transaction).await
}

async fn submit_programmable(
    cluster: &TestCluster,
    sender: SuiAddress,
    builder: ProgrammableTransactionBuilder,
) -> String {
    let gas = gas_object(cluster, sender).await;
    submit_programmable_with_gas(cluster, sender, gas, builder).await
}

async fn submit_programmable_with_gas(
    cluster: &TestCluster,
    sender: SuiAddress,
    gas: ObjectRef,
    builder: ProgrammableTransactionBuilder,
) -> String {
    let gas_price = cluster.wallet.get_reference_gas_price().await.unwrap();
    let data = TransactionData::new_programmable(
        sender,
        vec![gas],
        builder.finish(),
        DEFAULT_GAS_BUDGET,
        gas_price,
    );
    let signed_transaction = cluster.wallet.sign_transaction(&data).await;
    let expected_digest = signed_transaction.digest().to_string();

    let mut transaction = v2::Transaction::default();
    transaction.bcs = Some(v2::Bcs::serialize(signed_transaction.transaction_data()).unwrap());
    let mut request = v2::ExecuteTransactionRequest::default();
    request.transaction = Some(transaction);
    request.signatures = signed_transaction
        .tx_signatures()
        .iter()
        .map(|signature| {
            let mut message = v2::UserSignature::default();
            message.bcs = Some(v2::Bcs::from(signature.as_ref().to_owned()));
            message
        })
        .collect();
    request.read_mask = Some(FieldMask::from_paths(["digest"]));

    let mut client =
        v2::transaction_execution_service_client::TransactionExecutionServiceClient::connect(
            cluster.rpc_url().to_owned(),
        )
        .await
        .unwrap();
    let response = client
        .execute_transaction(request)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        response.transaction().digest.as_deref(),
        Some(expected_digest.as_str())
    );
    expected_digest
}

async fn transfer_self(cluster: &TestCluster, sender: SuiAddress) -> ExecutedTransaction {
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.transfer_sui(sender, None);
    execute_programmable(cluster, sender, builder).await
}

fn object_keys(transaction: &ExecutedTransaction) -> Vec<(String, u64)> {
    let objects = &transaction
        .objects
        .as_ref()
        .expect("objects should be populated when requested")
        .objects;
    assert!(
        !objects.is_empty(),
        "requested object set should be non-empty"
    );
    objects
        .iter()
        .map(|object| {
            (
                object
                    .object_id
                    .clone()
                    .expect("object_id should be populated when requested"),
                object
                    .version
                    .expect("version should be populated when requested"),
            )
        })
        .collect()
}

fn assert_identity_only_object_mask(transaction: &ExecutedTransaction) {
    let objects = &transaction
        .objects
        .as_ref()
        .expect("objects should be populated when requested")
        .objects;
    assert!(
        !objects.is_empty(),
        "requested object set should be non-empty"
    );
    for object in objects {
        assert!(object.object_id.is_some());
        assert!(object.version.is_some());
        assert!(object.bcs.is_none());
        assert!(object.digest.is_none());
        assert!(object.owner.is_none());
        assert!(object.object_type.is_none());
        assert!(object.has_public_transfer.is_none());
        assert!(object.contents.is_none());
        assert!(object.package.is_none());
        assert!(object.previous_transaction.is_none());
        assert!(object.storage_rebate.is_none());
        assert!(object.json.is_none());
        assert!(object.balance.is_none());
        assert!(object.display.is_none());
    }
}

/// Fold a watermark into the non-decreasing checkpoint tracker, asserting
/// subscription watermarks never move backwards.
fn assert_checkpoint_monotone(last: &mut Option<u64>, watermark: &v2::Watermark) {
    if let Some(checkpoint) = watermark.checkpoint {
        if let Some(prev) = *last {
            assert!(
                checkpoint >= prev,
                "checkpoint watermark went backwards: {prev} -> {checkpoint}"
            );
        }
        *last = Some(checkpoint);
    }
}

fn payload_message_count(cluster: &TestCluster, item_type: &str) -> u64 {
    let metric_families = cluster
        .fullnode_handle
        .sui_node
        .with(|node| node.prometheus_metrics_for_testing());
    metric_families
        .iter()
        .find(|family| family.name() == "subscription_payload_messages")
        .and_then(|family| {
            family.get_metric().iter().find(|metric| {
                metric
                    .get_label()
                    .iter()
                    .any(|label| label.name() == "type" && label.value() == item_type)
            })
        })
        .map(|metric| metric.counter.value() as u64)
        .unwrap_or(0)
}

#[sim_test]
async fn subscribe_transactions_sender_filter() {
    let cluster = subscription_cluster().await;
    let sender = cluster.get_address_0();

    let mut client = alpha_subscription_client(&cluster).await;
    let mut request = v2::SubscribeTransactionsRequest::default();
    request.read_mask = Some(FieldMask::from_paths([
        "digest",
        "transaction.digest",
        "effects.transaction_digest",
        "transaction_index",
        "objects.objects.object_id",
        "objects.objects.version",
        "balance_changes",
    ]));
    request.filter = Some(sender_tx_filter(sender, false));
    let mut stream = client
        .subscribe_transactions(request)
        .await
        .unwrap()
        .into_inner();

    let tx = transfer_self(&cluster, sender).await;
    let execution_digest = tx.digest.as_deref().expect("executed tx has a digest");
    let execution_transaction_digest = tx
        .transaction
        .as_ref()
        .expect("executed tx has a transaction")
        .digest
        .as_deref()
        .expect("executed transaction has a digest");
    let execution_effects_digest = tx
        .effects
        .as_ref()
        .expect("executed tx has effects")
        .transaction_digest
        .as_deref()
        .expect("executed effects have a transaction digest");
    assert_eq!(execution_transaction_digest, execution_digest);
    assert_eq!(execution_effects_digest, execution_digest);
    assert!(
        !tx.balance_changes.is_empty(),
        "execution response should contain balance changes"
    );
    let expected_digest = execution_digest.to_owned();

    let mut last_hi = None;
    let mut found = false;
    while let Some(frame) = stream.next().await {
        let frame = frame.unwrap();
        let watermark = frame.watermark.as_ref().expect("frame watermark");
        assert!(
            watermark.cursor.is_some(),
            "frame watermark carries a cursor"
        );
        assert_checkpoint_monotone(&mut last_hi, watermark);
        let Some(transaction) = frame.transaction.as_ref() else {
            continue;
        };
        assert!(transaction.transaction_index.is_some());
        assert_identity_only_object_mask(transaction);
        assert_eq!(
            object_keys(transaction),
            object_keys(&tx),
            "subscription objects should match the execution response"
        );
        assert!(!transaction.balance_changes.is_empty());
        assert_eq!(transaction.balance_changes, tx.balance_changes);
        let digest = transaction
            .digest
            .as_deref()
            .expect("digest requested in read mask");
        let nested_transaction_digest = transaction
            .transaction
            .as_ref()
            .expect("transaction requested in read mask")
            .digest
            .as_deref()
            .expect("transaction digest requested in read mask");
        let effects_transaction_digest = transaction
            .effects
            .as_ref()
            .expect("effects requested in read mask")
            .transaction_digest
            .as_deref()
            .expect("effects transaction digest requested in read mask");
        assert_eq!(
            digest,
            expected_digest.as_str(),
            "only sender-filtered items"
        );
        assert_eq!(nested_transaction_digest, expected_digest.as_str());
        assert_eq!(effects_transaction_digest, expected_digest.as_str());
        found = true;
        break;
    }
    assert!(found, "transfer should arrive on the filtered stream");
    drop(stream);

    let mut request = v2::SubscribeTransactionsRequest::default();
    request.read_mask = Some(FieldMask::from_paths(["objects"]));
    request.filter = Some(sender_tx_filter(sender, false));
    let mut objects_stream = client
        .subscribe_transactions(request)
        .await
        .unwrap()
        .into_inner();
    let second_tx = transfer_self(&cluster, sender).await;
    let objects_transaction = loop {
        let frame = objects_stream
            .next()
            .await
            .expect("objects-only subscription should remain open")
            .unwrap();
        if let Some(transaction) = frame.transaction {
            break transaction;
        }
    };

    assert_eq!(
        object_keys(&objects_transaction),
        object_keys(&second_tx),
        "objects-only subscription should match the execution response"
    );
    assert!(objects_transaction.digest.is_none());
    assert!(objects_transaction.transaction.is_none());
    assert!(objects_transaction.signatures.is_empty());
    assert!(objects_transaction.effects.is_none());
    assert!(objects_transaction.events.is_none());
    assert!(objects_transaction.checkpoint.is_none());
    assert!(objects_transaction.timestamp.is_none());
    assert!(objects_transaction.balance_changes.is_empty());
    assert!(objects_transaction.transaction_index.is_none());
}

#[sim_test]
async fn subscribe_transactions_unfiltered() {
    let cluster = subscription_cluster().await;
    let sender = cluster.get_address_0();

    let mut client = alpha_subscription_client(&cluster).await;
    let mut request = v2::SubscribeTransactionsRequest::default();
    request.read_mask = Some(FieldMask::from_paths([
        "digest",
        "transaction_index",
        "checkpoint",
    ]));
    // No filter: the stream must deliver every transaction, exercising the
    // `AllTransactions` synthesis and its `0..tx_count` index expansion.
    let mut stream = client
        .subscribe_transactions(request)
        .await
        .unwrap()
        .into_inner();

    let tx = transfer_self(&cluster, sender).await;
    let expected_digest = tx.digest().to_owned();
    let tx_checkpoint = tx.checkpoint.expect("executed tx has a checkpoint");

    let start_frame = stream.next().await.expect("stream open").unwrap();
    assert!(
        start_frame.transaction.is_none(),
        "unfiltered transaction subscription starts with a progress-only frame"
    );
    let start_watermark = start_frame
        .watermark
        .as_ref()
        .expect("start frame watermark");
    assert!(
        start_watermark.cursor.is_some(),
        "start frame watermark carries a cursor"
    );
    assert!(
        start_watermark.checkpoint.is_some(),
        "start frame covers the checkpoint before subscription entry"
    );
    let mut last_hi = None;
    assert_checkpoint_monotone(&mut last_hi, start_watermark);

    // Collect every transaction the unfiltered stream reports for the
    // transfer's checkpoint, stopping once a later checkpoint or a boundary
    // watermark proves it complete.
    let mut indices = Vec::new();
    let mut digests = Vec::new();
    loop {
        let frame = stream.next().await.expect("stream open").unwrap();
        let watermark = frame.watermark.as_ref().expect("frame watermark");
        assert!(
            watermark.cursor.is_some(),
            "frame watermark carries a cursor"
        );
        assert_checkpoint_monotone(&mut last_hi, watermark);
        if let Some(transaction) = frame.transaction.as_ref() {
            let checkpoint = transaction.checkpoint.expect("checkpoint in read mask");
            if checkpoint > tx_checkpoint {
                break;
            }
            if checkpoint < tx_checkpoint {
                continue;
            }
            indices.push(transaction.transaction_index.expect("index in read mask"));
            digests.push(transaction.digest.clone().expect("digest in read mask"));
        } else if watermark.checkpoint.is_some_and(|cp| cp >= tx_checkpoint) {
            break;
        }
    }

    assert!(
        digests.contains(&expected_digest),
        "unfiltered stream must deliver the sender's own transfer: {digests:?}"
    );
    assert!(
        digests.iter().any(|digest| *digest != expected_digest),
        "unfiltered stream also delivers transactions this sender never issued: {digests:?}"
    );
    indices.sort_unstable();
    assert_eq!(
        indices,
        (0..indices.len() as u64).collect::<Vec<_>>(),
        "AllTransactions expands to a gap-free 0..n index range: {indices:?}"
    );
}

#[sim_test]
async fn subscribe_checkpoints_filtered_and_unfiltered() {
    let cluster = subscription_cluster().await;
    let sender = cluster.get_address_0();

    let mut client = alpha_subscription_client(&cluster).await;

    let mut request = v2::SubscribeCheckpointsRequest::default();
    request.read_mask = Some(FieldMask::from_paths(["sequence_number"]));
    let mut unfiltered = client
        .subscribe_checkpoints(request)
        .await
        .unwrap()
        .into_inner();

    let mut request = v2::SubscribeCheckpointsRequest::default();
    request.read_mask = Some(FieldMask::from_paths(["sequence_number"]));
    request.filter = Some(sender_tx_filter(sender, false));
    let mut filtered = client
        .subscribe_checkpoints(request)
        .await
        .unwrap()
        .into_inner();

    let tx = transfer_self(&cluster, sender).await;
    let tx_checkpoint = tx.checkpoint.expect("executed tx has a checkpoint");

    // Unfiltered: consecutive checkpoint items, each carrying its own
    // sequence number as the covered cursor.
    let mut last_seq = None;
    let mut items = 0;
    while items < 5 {
        let frame = unfiltered.next().await.expect("stream open").unwrap();
        let cursor = frame.cursor.expect("cursor present on every frame");
        let checkpoint = frame
            .checkpoint
            .as_ref()
            .expect("unfiltered checkpoint subscription only emits items");
        let sequence_number = checkpoint
            .sequence_number
            .expect("sequence_number requested in read mask");
        assert_eq!(cursor, sequence_number, "an emitted checkpoint is complete");
        if let Some(last) = last_seq {
            assert_eq!(sequence_number, last + 1, "consecutive checkpoints");
        }
        last_seq = Some(sequence_number);
        items += 1;
    }

    // Filtered: cursors advance monotonically across progress-only and item
    // frames, and the first matching checkpoint is the transfer's.
    let mut last_cursor = None;
    loop {
        let frame = filtered.next().await.expect("stream open").unwrap();
        let cursor = frame.cursor.expect("cursor present on every frame");
        if let Some(previous) = last_cursor {
            assert!(
                cursor >= previous,
                "checkpoint cursor went backwards: {previous} -> {cursor}"
            );
        }
        last_cursor = Some(cursor);
        let Some(checkpoint) = frame.checkpoint.as_ref() else {
            continue;
        };
        let sequence_number = checkpoint
            .sequence_number
            .expect("sequence_number requested in read mask");
        assert_eq!(cursor, sequence_number, "item cursor matches checkpoint");
        assert_eq!(sequence_number, tx_checkpoint);
        break;
    }
}

#[sim_test]
async fn subscribe_events_filtered() {
    let cluster = subscription_cluster().await;
    let sender = cluster.get_address_0();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/rpc/data/ledger_history/event/emit_test_event");
    let (pkg, _) = super::publish_package(&cluster, sender, path).await;

    let mut client = alpha_subscription_client(&cluster).await;
    let module = format!("{}::emit_test_event", pkg.to_canonical_string(true));
    let mut request = v2::SubscribeEventsRequest::default();
    request.read_mask = Some(FieldMask::from_paths([
        "checkpoint",
        "transaction_digest",
        "transaction_index",
        "event_index",
        "event_type",
    ]));
    request.filter = Some(emit_module_event_filter(&module));
    let mut stream = client.subscribe_events(request).await.unwrap().into_inner();

    let mut builder = ProgrammableTransactionBuilder::new();
    builder.programmable_move_call(
        pkg,
        move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
        move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
        vec![],
        vec![],
    );
    let tx = execute_programmable(&cluster, sender, builder).await;
    let expected_digest = tx.digest().to_owned();
    let tx_checkpoint = tx.checkpoint.expect("executed tx has a checkpoint");

    let mut saw_start_frame = false;
    loop {
        let frame = stream.next().await.expect("stream open").unwrap();
        let watermark = frame.watermark.as_ref().expect("frame watermark");
        assert!(
            watermark.cursor.is_some(),
            "frame watermark carries a cursor"
        );
        let Some(proto_event) = frame.event.as_ref() else {
            assert!(
                watermark.checkpoint.is_some(),
                "event start and progress frames carry checkpoint coverage"
            );
            saw_start_frame = true;
            continue;
        };
        assert!(
            saw_start_frame,
            "filtered event subscription delivers its start frame before a matching event"
        );
        assert_eq!(
            proto_event.transaction_digest.as_deref(),
            Some(&*expected_digest)
        );
        assert_eq!(proto_event.checkpoint, Some(tx_checkpoint));
        assert_eq!(proto_event.event_index, Some(0));
        assert!(proto_event.transaction_index.is_some());
        let event_type = proto_event
            .event_type
            .as_deref()
            .expect("event_type requested in read mask");
        assert!(
            event_type.contains("emit_test_event::TestEvent"),
            "unexpected event type {event_type}"
        );
        break;
    }
}

#[sim_test]
async fn subscribe_events_unfiltered() {
    let cluster = subscription_cluster().await;
    let sender = cluster.get_address_0();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/rpc/data/ledger_history/event/emit_test_event");
    let (pkg, _) = super::publish_package(&cluster, sender, path).await;

    let mut client = alpha_subscription_client(&cluster).await;
    let mut request = v2::SubscribeEventsRequest::default();
    request.read_mask = Some(FieldMask::from_paths([
        "checkpoint",
        "transaction_digest",
        "transaction_index",
        "event_index",
    ]));
    // No filter: the stream must deliver every event, exercising the
    // `AllEvents` synthesis and its per-transaction index expansion.
    let mut stream = client.subscribe_events(request).await.unwrap().into_inner();

    // One transaction emitting two events, so `AllEvents` must expand to both.
    let mut builder = ProgrammableTransactionBuilder::new();
    for _ in 0..2 {
        builder.programmable_move_call(
            pkg,
            move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
            move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
            vec![],
            vec![],
        );
    }
    let tx = execute_programmable(&cluster, sender, builder).await;
    let expected_digest = tx.digest().to_owned();
    let tx_checkpoint = tx.checkpoint.expect("executed tx has a checkpoint");

    let start_frame = stream.next().await.expect("stream open").unwrap();
    assert!(
        start_frame.event.is_none(),
        "unfiltered event subscription starts with a progress-only frame"
    );
    let start_watermark = start_frame
        .watermark
        .as_ref()
        .expect("start frame watermark");
    assert!(
        start_watermark.cursor.is_some(),
        "start frame watermark carries a cursor"
    );
    assert!(
        start_watermark.checkpoint.is_some(),
        "start frame covers the checkpoint before subscription entry"
    );
    let mut last_hi = None;
    assert_checkpoint_monotone(&mut last_hi, start_watermark);

    // Collect our transaction's events from the emitting checkpoint. Any other
    // transactions' events are ignored: the point is that the unfiltered
    // stream expands our tx's events, in order, with no filter registered.
    let mut event_indices = Vec::new();
    loop {
        let frame = stream.next().await.expect("stream open").unwrap();
        let watermark = frame.watermark.as_ref().expect("frame watermark");
        assert!(
            watermark.cursor.is_some(),
            "frame watermark carries a cursor"
        );
        assert_checkpoint_monotone(&mut last_hi, watermark);
        if let Some(event) = frame.event.as_ref() {
            let checkpoint = event.checkpoint.expect("checkpoint in read mask");
            if checkpoint > tx_checkpoint {
                break;
            }
            if checkpoint < tx_checkpoint {
                continue;
            }
            if event.transaction_digest.as_deref() == Some(&*expected_digest) {
                assert!(event.transaction_index.is_some(), "tx index in read mask");
                event_indices.push(event.event_index.expect("event index in read mask"));
            }
        } else if watermark.checkpoint.is_some_and(|cp| cp >= tx_checkpoint) {
            break;
        }
    }

    assert_eq!(
        event_indices,
        vec![0, 1],
        "AllEvents delivers every event of the emitting transaction, in order: {event_indices:?}"
    );
}

#[sim_test]
async fn subscribe_watermark_ticks_on_sparse_filter() {
    let cluster = subscription_cluster().await;

    // A sender that never transacts: after the initial progress-only frame,
    // the stream must still make progress via interval ticks.
    let unused = SuiAddress::random_for_testing_only();
    let mut client = alpha_subscription_client(&cluster).await;
    let mut request = v2::SubscribeTransactionsRequest::default();
    request.read_mask = Some(FieldMask::from_paths(["digest"]));
    request.filter = Some(sender_tx_filter(unused, false));
    let mut stream = client
        .subscribe_transactions(request)
        .await
        .unwrap()
        .into_inner();

    let start = stream.next().await.expect("stream open").unwrap();
    assert!(
        start.transaction.is_none(),
        "filtered subscription starts with a progress-only frame"
    );
    let start_watermark = start.watermark.expect("start frame watermark");
    assert!(
        start_watermark.cursor.is_some(),
        "start frame carries a resume cursor"
    );
    let start_checkpoint = start_watermark
        .checkpoint
        .expect("start frame covers the checkpoint before subscription entry");

    let mut ticks = Vec::new();
    while ticks.len() < 3 {
        let frame = stream.next().await.expect("stream open").unwrap();
        assert!(
            frame.transaction.is_none(),
            "no item can match an unused sender: {:?}",
            frame.transaction
        );
        let watermark = frame.watermark.expect("frame watermark");
        assert!(watermark.cursor.is_some(), "tick carries a resume cursor");
        let checkpoint = watermark
            .checkpoint
            .expect("ascending stream sets checkpoint");
        ticks.push(checkpoint);
    }
    assert!(
        ticks[0] > start_checkpoint,
        "periodic ticks must advance beyond the start boundary: {start_checkpoint} -> {}",
        ticks[0]
    );
    assert!(
        ticks.windows(2).all(|pair| pair[0] < pair[1]),
        "tick boundaries must strictly increase: {ticks:?}"
    );
}

#[sim_test]
async fn subscription_cursor_backfills_via_list() {
    let cluster = subscription_cluster().await;
    let sender = cluster.get_address_0();

    let mut client = alpha_subscription_client(&cluster).await;
    let mut request = v2::SubscribeTransactionsRequest::default();
    request.read_mask = Some(FieldMask::from_paths(["digest"]));
    request.filter = Some(sender_tx_filter(sender, false));
    let mut stream = client
        .subscribe_transactions(request)
        .await
        .unwrap()
        .into_inner();

    let tx1 = transfer_self(&cluster, sender).await;
    let digest1 = tx1.digest().to_owned();

    // Take transfer #1's item watermark as the client's resume point, then
    // drop the subscription.
    let mut resume_cursor: Option<Bytes> = None;
    while resume_cursor.is_none() {
        let frame = stream.next().await.expect("stream open").unwrap();
        let watermark = frame.watermark.expect("frame watermark");
        assert!(
            watermark.cursor.is_some(),
            "frame watermark carries a cursor"
        );
        let Some(transaction) = frame.transaction.as_ref() else {
            continue;
        };
        let digest = transaction
            .digest
            .as_deref()
            .expect("digest requested in read mask");
        assert_eq!(digest, digest1);
        resume_cursor = watermark.cursor;
    }
    drop(stream);

    // Transfer #2 happens while unsubscribed; replay the gap via List.
    let tx2 = transfer_self(&cluster, sender).await;
    let digest2 = tx2.digest().to_owned();

    let mut ledger = LedgerServiceClient::connect(cluster.rpc_url().to_owned())
        .await
        .unwrap();
    let mut options = v2::QueryOptions::default();
    options.limit = Some(100);
    options.after = resume_cursor;
    let mut request = v2::ListTransactionsRequest::default();
    request.read_mask = Some(FieldMask::from_paths(["digest"]));
    request.filter = Some(sender_tx_filter(sender, false));
    request.options = Some(options);
    let mut list_stream = ledger
        .list_transactions(request)
        .await
        .unwrap()
        .into_inner();

    let mut digests = Vec::new();
    while let Some(response) = list_stream.message().await.unwrap() {
        if let Some(digest) = response.transaction.and_then(|tx| tx.digest) {
            digests.push(digest);
        }
    }
    assert!(
        digests.contains(&digest2),
        "backfill must return the missed transfer: {digests:?}"
    );
    assert!(
        !digests.contains(&digest1),
        "backfill must resume past the already-delivered transfer: {digests:?}"
    );
}

/// Pins rendering parity between subscription payloads and the unary Get
/// APIs clients use to backfill gaps: for the same read mask, a
/// SubscribeTransactions payload equals GetTransaction's transaction and a
/// SubscribeCheckpoints payload equals GetCheckpoint's checkpoint, including
/// resolved effects object types and event JSON.
#[sim_test]
async fn subscription_payloads_match_unary_rendering() {
    let cluster = subscription_cluster().await;
    let sender = cluster.get_address_0();

    let transaction_mask = FieldMask::from_paths([
        "digest",
        "effects.changed_objects",
        "effects.status",
        "events.events.event_type",
        "events.events.json",
    ]);
    let checkpoint_mask = FieldMask::from_paths([
        "sequence_number",
        "transactions.digest",
        "transactions.effects.changed_objects",
        "transactions.effects.status",
        "transactions.events.events.json",
    ]);

    let mut client = alpha_subscription_client(&cluster).await;
    let mut request = v2::SubscribeTransactionsRequest::default();
    request.read_mask = Some(transaction_mask.clone());
    request.filter = Some(sender_tx_filter(sender, false));
    let mut transaction_stream = client
        .subscribe_transactions(request)
        .await
        .unwrap()
        .into_inner();

    let mut request = v2::SubscribeCheckpointsRequest::default();
    request.read_mask = Some(checkpoint_mask.clone());
    request.filter = Some(sender_tx_filter(sender, false));
    let mut checkpoint_stream = client
        .subscribe_checkpoints(request)
        .await
        .unwrap()
        .into_inner();

    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/rpc/data/ledger_history/event/emit_test_event");
    let (pkg, _) = super::publish_package(&cluster, sender, path).await;
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.programmable_move_call(
        pkg,
        move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
        move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
        vec![],
        vec![],
    );
    let tx = execute_programmable(&cluster, sender, builder).await;
    let expected_digest = tx.digest().to_owned();
    let expected_checkpoint = tx.checkpoint.expect("executed tx has a checkpoint");

    // The package publish also matches the sender filter; skip its payload
    // along with progress-only frames.
    let subscribed_transaction = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let frame = transaction_stream
                .next()
                .await
                .expect("transaction subscription should remain open")
                .unwrap();
            let Some(transaction) = frame.transaction else {
                continue;
            };
            if transaction.digest.as_deref() == Some(expected_digest.as_str()) {
                break transaction;
            }
        }
    })
    .await
    .expect("event transaction should arrive on the transaction subscription");

    let subscribed_checkpoint = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let frame = checkpoint_stream
                .next()
                .await
                .expect("checkpoint subscription should remain open")
                .unwrap();
            let Some(checkpoint) = frame.checkpoint else {
                continue;
            };
            if checkpoint.sequence_number == Some(expected_checkpoint) {
                break checkpoint;
            }
        }
    })
    .await
    .expect("event transaction's checkpoint should arrive on the checkpoint subscription");

    // Guard against an equality where both sides are trivially empty.
    let changed_objects = &subscribed_transaction
        .effects
        .as_ref()
        .expect("effects requested in read mask")
        .changed_objects;
    assert!(
        changed_objects
            .iter()
            .any(|object| object.object_type.as_deref().is_some_and(|t| !t.is_empty())),
        "subscribed effects should resolve changed object types: {changed_objects:?}"
    );
    let events = &subscribed_transaction
        .events
        .as_ref()
        .expect("events requested in read mask")
        .events;
    assert!(!events.is_empty(), "transaction should emit a Move event");
    assert!(
        events.iter().all(|event| event.json.is_some()),
        "every subscribed event should carry rendered json: {events:?}"
    );

    let mut ledger = LedgerServiceClient::connect(cluster.rpc_url().to_owned())
        .await
        .unwrap();

    let mut request = v2::GetTransactionRequest::default();
    request.digest = Some(expected_digest.clone());
    request.read_mask = Some(transaction_mask);
    let unary_transaction = ledger
        .get_transaction(request)
        .await
        .unwrap()
        .into_inner()
        .transaction
        .expect("GetTransaction should return the transaction");
    assert_eq!(
        subscribed_transaction, unary_transaction,
        "SubscribeTransactions payload should match GetTransaction rendering"
    );

    let unary_checkpoint = ledger
        .get_checkpoint(
            v2::GetCheckpointRequest::by_sequence_number(expected_checkpoint)
                .with_read_mask(checkpoint_mask),
        )
        .await
        .unwrap()
        .into_inner()
        .checkpoint
        .expect("GetCheckpoint should return the checkpoint");
    assert_eq!(
        subscribed_checkpoint, unary_checkpoint,
        "SubscribeCheckpoints payload should match GetCheckpoint rendering"
    );
}

#[sim_test]
async fn subscribe_transactions_unanchored_negation() {
    let cluster = subscription_cluster().await;
    let sender_0 = cluster.get_address_0();
    let sender_1 = cluster.get_address_1();

    // NOT sender=address_1: matches every transaction (including system
    // transactions) except address_1's.
    let mut client = alpha_subscription_client(&cluster).await;
    let mut request = v2::SubscribeTransactionsRequest::default();
    request.read_mask = Some(FieldMask::from_paths(["digest"]));
    request.filter = Some(sender_tx_filter(sender_1, true));
    let mut stream = client
        .subscribe_transactions(request)
        .await
        .unwrap()
        .into_inner();

    let tx0 = transfer_self(&cluster, sender_0).await;
    let digest0 = tx0.digest().to_owned();
    let tx1 = transfer_self(&cluster, sender_1).await;
    let digest1 = tx1.digest().to_owned();
    // Once the watermark passes tx1's checkpoint, every matching item of
    // that checkpoint has been delivered.
    let bound = tx1.checkpoint.expect("executed tx has a checkpoint");

    let mut digests = Vec::new();
    loop {
        let frame = stream.next().await.expect("stream open").unwrap();
        let watermark = frame.watermark.expect("frame watermark");
        if let Some(transaction) = frame.transaction.as_ref() {
            let digest = transaction
                .digest
                .as_deref()
                .expect("digest requested in read mask");
            digests.push(digest.to_owned());
        }
        if watermark.checkpoint.is_some_and(|hi| hi >= bound) {
            break;
        }
    }
    assert!(
        digests.contains(&digest0),
        "address_0's transfer satisfies the negation: {digests:?}"
    );
    assert!(
        !digests.contains(&digest1),
        "address_1's transfer must be excluded: {digests:?}"
    );
}

#[sim_test]
async fn filtered_subscription_first_frame_is_progress_only() {
    let cluster = subscription_cluster().await;
    let sender = cluster.get_address_0();
    let filter = sender_tx_filter(sender, false);

    let mut client = alpha_subscription_client(&cluster).await;

    let mut transaction_request = v2::SubscribeTransactionsRequest::default();
    transaction_request.read_mask = Some(FieldMask::from_paths(["digest"]));
    transaction_request.filter = Some(filter.clone());
    let mut transactions = client
        .subscribe_transactions(transaction_request)
        .await
        .unwrap()
        .into_inner();

    let mut checkpoint_request = v2::SubscribeCheckpointsRequest::default();
    checkpoint_request.read_mask = Some(FieldMask::from_paths(["sequence_number"]));
    checkpoint_request.filter = Some(filter);
    let mut checkpoints = client
        .subscribe_checkpoints(checkpoint_request)
        .await
        .unwrap()
        .into_inner();

    let transaction_start = transactions
        .next()
        .await
        .expect("transaction stream open")
        .unwrap();
    assert!(
        transaction_start.transaction.is_none(),
        "filtered transaction subscription starts with a progress-only frame"
    );
    assert!(
        transaction_start
            .watermark
            .as_ref()
            .is_some_and(|watermark| watermark.cursor.is_some()),
        "transaction start frame carries a watermark and cursor"
    );
    assert!(
        transaction_start
            .watermark
            .as_ref()
            .and_then(|watermark| watermark.checkpoint)
            .is_some(),
        "transaction start frame covers the checkpoint before subscription entry",
    );

    let checkpoint_start = checkpoints
        .next()
        .await
        .expect("checkpoint stream open")
        .unwrap();
    assert!(
        checkpoint_start.checkpoint.is_none(),
        "filtered checkpoint subscription starts with a progress-only frame"
    );
    assert!(
        checkpoint_start.cursor.is_some(),
        "checkpoint start frame carries a cursor"
    );

    let tx = transfer_self(&cluster, sender).await;
    let expected_digest = tx.digest().to_owned();
    let expected_checkpoint = tx.checkpoint.expect("executed tx has a checkpoint");

    loop {
        let frame = transactions
            .next()
            .await
            .expect("transaction stream open")
            .unwrap();
        assert!(
            frame
                .watermark
                .as_ref()
                .is_some_and(|watermark| watermark.cursor.is_some()),
            "every transaction frame carries a watermark and cursor"
        );
        let Some(transaction) = frame.transaction.as_ref() else {
            continue;
        };
        assert_eq!(
            transaction.digest.as_deref(),
            Some(&*expected_digest),
            "matching transaction arrives after the start frame"
        );
        break;
    }

    loop {
        let frame = checkpoints
            .next()
            .await
            .expect("checkpoint stream open")
            .unwrap();
        let cursor = frame.cursor.expect("cursor present on every frame");
        let Some(checkpoint) = frame.checkpoint.as_ref() else {
            continue;
        };
        let sequence_number = checkpoint
            .sequence_number
            .expect("sequence_number requested in read mask");
        assert_eq!(cursor, sequence_number, "item cursor matches checkpoint");
        assert_eq!(
            sequence_number, expected_checkpoint,
            "matching checkpoint arrives after the start frame"
        );
        break;
    }
}

#[sim_test]
async fn subscribe_with_invalid_filter_is_rejected() {
    let cluster = subscription_cluster().await;

    // A present filter with zero terms is invalid, and is rejected on stream
    // open rather than surfacing as a stream error.
    let mut client = alpha_subscription_client(&cluster).await;
    let mut request = v2::SubscribeTransactionsRequest::default();
    request.filter = Some(v2::TransactionFilter::default());
    let status = client
        .subscribe_transactions(request)
        .await
        .expect_err("empty filter terms must be rejected");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

#[sim_test]
async fn subscription_payload_metric_records_emitted_items() {
    let cluster = subscription_cluster().await;
    let package_sender = cluster.get_address_0();
    let sender = cluster.get_address_2();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/rpc/data/ledger_history/event/emit_test_event");
    let (pkg, _) = super::publish_package(&cluster, package_sender, path).await;
    let module = format!("{}::emit_test_event", pkg.to_canonical_string(true));

    let mut client = alpha_subscription_client(&cluster).await;
    let mut checkpoint_request = v2::SubscribeCheckpointsRequest::default();
    checkpoint_request.filter = Some(sender_tx_filter(sender, false));
    let mut checkpoints = client
        .subscribe_checkpoints(checkpoint_request)
        .await
        .unwrap()
        .into_inner();

    let mut transaction_request = v2::SubscribeTransactionsRequest::default();
    transaction_request.filter = Some(sender_tx_filter(sender, false));
    let mut transactions = client
        .subscribe_transactions(transaction_request)
        .await
        .unwrap()
        .into_inner();

    let mut event_request = v2::SubscribeEventsRequest::default();
    event_request.filter = Some(emit_module_event_filter(&module));
    let mut events = client
        .subscribe_events(event_request)
        .await
        .unwrap()
        .into_inner();

    let checkpoint_start = checkpoints
        .next()
        .await
        .expect("checkpoint stream open")
        .unwrap();
    assert!(checkpoint_start.checkpoint.is_none());

    let transaction_start = transactions
        .next()
        .await
        .expect("transaction stream open")
        .unwrap();
    assert!(transaction_start.transaction.is_none());

    let event_start = events.next().await.expect("event stream open").unwrap();
    assert!(event_start.event.is_none());

    let checkpoint_baseline = payload_message_count(&cluster, "checkpoint");
    let transaction_baseline = payload_message_count(&cluster, "transaction");
    let event_baseline = payload_message_count(&cluster, "event");

    let mut builder = ProgrammableTransactionBuilder::new();
    for _ in 0..2 {
        builder.programmable_move_call(
            pkg,
            move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
            move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
            vec![],
            vec![],
        );
    }
    let expected_digest = submit_programmable(&cluster, sender, builder).await;

    let checkpoint = loop {
        let frame = checkpoints
            .next()
            .await
            .expect("checkpoint stream open")
            .unwrap();
        if let Some(checkpoint) = frame.checkpoint {
            break checkpoint;
        }
    };
    assert!(checkpoint.sequence_number.is_some());

    let transaction = loop {
        let frame = transactions
            .next()
            .await
            .expect("transaction stream open")
            .unwrap();
        if let Some(transaction) = frame.transaction {
            break transaction;
        }
    };
    assert_eq!(transaction.digest.as_deref(), Some(&*expected_digest));

    let mut emitted_events = 0;
    while emitted_events < 2 {
        let frame = events.next().await.expect("event stream open").unwrap();
        if frame.event.is_some() {
            emitted_events += 1;
        }
    }

    let checkpoint_delta = payload_message_count(&cluster, "checkpoint") - checkpoint_baseline;
    let transaction_delta = payload_message_count(&cluster, "transaction") - transaction_baseline;
    let event_delta = payload_message_count(&cluster, "event") - event_baseline;
    assert_eq!(checkpoint_delta, 1);
    assert_eq!(transaction_delta, 1);
    assert_eq!(event_delta, 2);
}

#[sim_test]
async fn subscription_payload_metric_excludes_progress_frames() {
    let cluster = subscription_cluster().await;
    let mut client = alpha_subscription_client(&cluster).await;
    let mut request = v2::SubscribeCheckpointsRequest::default();
    request.filter = Some(sender_tx_filter(cluster.get_address_0(), false));
    let mut checkpoints = client
        .subscribe_checkpoints(request)
        .await
        .unwrap()
        .into_inner();
    let checkpoint_baseline = payload_message_count(&cluster, "checkpoint");

    let progress = checkpoints
        .next()
        .await
        .expect("checkpoint stream open")
        .unwrap();
    assert!(progress.checkpoint.is_none());
    assert_eq!(
        payload_message_count(&cluster, "checkpoint"),
        checkpoint_baseline
    );
}

/// `(checkpoint, transaction_index, event_index)`: an item's key, or a frame's
/// `cursor_position` (the boundary right before the item with that key), with the indexes a
/// stream does not use left at 0. Ordered lexicographically, as ledger positions are.
type LedgerPoint = (u64, u64, u32);

/// Checks the `cursor_position` of each frame of a subscription, an ascending scan, in stream
/// order: an item frame resumes right after its item; a progress frame carries a Boundary cursor
/// and sits at the start of a checkpoint; positions never regress; and every delivered item lies
/// before each later frame's position.
#[derive(Default)]
struct SubscriptionPositions {
    last_position: Option<LedgerPoint>,
    last_item: Option<LedgerPoint>,
    progress_frames: usize,
}

impl SubscriptionPositions {
    /// Checks the next frame, carrying `watermark` and either the item keyed `item.0`, whose
    /// next boundary is `item.1`, or no item. Returns the frame's position.
    fn observe(
        &mut self,
        item: Option<(LedgerPoint, LedgerPoint)>,
        watermark: &v2::Watermark,
    ) -> LedgerPoint {
        let cursor = watermark.cursor.as_ref().expect("frame cursor");
        let token = CursorToken::decode(cursor).expect("cursor decodes");
        let carried = token.position.public_position();
        let carried = (
            carried.checkpoint,
            carried.transaction_index,
            carried.event_index,
        );
        let position = watermark
            .cursor_position
            .as_ref()
            .map(|position| {
                (
                    position.checkpoint.unwrap_or(0),
                    position.transaction_index.unwrap_or(0),
                    position.event_index.unwrap_or(0),
                )
            })
            .expect("every subscription frame carries a cursor_position");
        match item {
            Some((key, above_key)) => {
                assert_eq!(
                    position, above_key,
                    "an item frame resumes right after its item {key:?}"
                );
                assert_eq!(
                    carried, key,
                    "an item cursor carries its item's key: {token:?}"
                );
                if let Some(last_item) = self.last_item {
                    assert!(
                        key > last_item,
                        "items arrive in ledger order: {last_item:?} then {key:?}"
                    );
                }
                self.last_item = Some(key);
            }
            None => {
                assert_eq!(
                    token.kind,
                    CursorKind::Boundary,
                    "a progress frame carries a Boundary cursor: {token:?}"
                );
                assert_eq!(
                    (position.1, position.2),
                    (0, 0),
                    "a progress frame sits at the start of a checkpoint: {position:?}"
                );
                assert_eq!(
                    carried, position,
                    "a progress cursor carries the boundary it names: {token:?}"
                );
                self.progress_frames += 1;
            }
        }
        if let Some(last_position) = self.last_position {
            assert!(
                position >= last_position,
                "position regressed from {last_position:?} to {position:?}"
            );
        }
        if let Some(last_item) = self.last_item {
            assert!(
                last_item < position,
                "delivered item {last_item:?} lies at or past position {position:?}"
            );
        }
        self.last_position = Some(position);
        position
    }
}

/// Every SubscribeTransactions and SubscribeEvents frame, filtered or not, carries a
/// `cursor_position` that passes [`SubscriptionPositions::observe`].
#[sim_test]
async fn subscription_cursor_positions() {
    let cluster = subscription_cluster().await;
    let sender = cluster.get_address_0();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/rpc/data/ledger_history/event/emit_test_event");
    let (pkg, _) = super::publish_package(&cluster, sender, path).await;
    let module = format!("{}::emit_test_event", pkg.to_canonical_string(true));

    let mut client = alpha_subscription_client(&cluster).await;
    let mut transaction_streams = Vec::new();
    for filter in [None, Some(sender_tx_filter(sender, false))] {
        let mut request = v2::SubscribeTransactionsRequest::default();
        request.read_mask = Some(FieldMask::from_paths([
            "digest",
            "checkpoint",
            "transaction_index",
        ]));
        request.filter = filter;
        let stream = client.subscribe_transactions(request).await.unwrap();
        transaction_streams.push(stream.into_inner());
    }
    let mut event_streams = Vec::new();
    for filter in [None, Some(emit_module_event_filter(&module))] {
        let mut request = v2::SubscribeEventsRequest::default();
        request.read_mask = Some(FieldMask::from_paths([
            "checkpoint",
            "transaction_digest",
            "transaction_index",
            "event_index",
        ]));
        request.filter = filter;
        let stream = client.subscribe_events(request).await.unwrap();
        event_streams.push(stream.into_inner());
    }

    // One transaction emitting two events.
    let mut builder = ProgrammableTransactionBuilder::new();
    for _ in 0..2 {
        builder.programmable_move_call(
            pkg,
            move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
            move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
            vec![],
            vec![],
        );
    }
    let tx = execute_programmable(&cluster, sender, builder).await;
    let digest = tx.digest().to_owned();
    let tx_checkpoint = tx.checkpoint.expect("executed tx has a checkpoint");

    // Read each stream until a position past the transaction's checkpoint.
    for mut stream in transaction_streams {
        let mut positions = SubscriptionPositions::default();
        let mut delivered = false;
        loop {
            let frame = stream.next().await.expect("stream open").unwrap();
            let watermark = frame.watermark.as_ref().expect("frame watermark");
            let item = frame.transaction.as_ref().map(|transaction| {
                delivered |= transaction.digest.as_deref() == Some(digest.as_str());
                let key = (
                    transaction.checkpoint.expect("checkpoint in read mask"),
                    transaction.transaction_index.expect("index in read mask"),
                    0,
                );
                (key, (key.0, key.1 + 1, 0))
            });
            if positions.observe(item, watermark).0 > tx_checkpoint {
                break;
            }
        }
        assert!(delivered, "the stream delivers the transaction {digest}");
        assert!(
            positions.progress_frames > 0,
            "the stream sends progress frames"
        );
    }
    for mut stream in event_streams {
        let mut positions = SubscriptionPositions::default();
        let mut delivered_event_indexes = Vec::new();
        loop {
            let frame = stream.next().await.expect("stream open").unwrap();
            let watermark = frame.watermark.as_ref().expect("frame watermark");
            let item = frame.event.as_ref().map(|event| {
                let key = (
                    event.checkpoint.expect("checkpoint in read mask"),
                    event
                        .transaction_index
                        .expect("transaction index in read mask"),
                    event.event_index.expect("event index in read mask"),
                );
                if event.transaction_digest.as_deref() == Some(digest.as_str()) {
                    delivered_event_indexes.push(key.2);
                }
                (key, (key.0, key.1, key.2 + 1))
            });
            if positions.observe(item, watermark).0 > tx_checkpoint {
                break;
            }
        }
        assert_eq!(
            delivered_event_indexes,
            vec![0, 1],
            "the stream delivers both events of {digest}"
        );
        assert!(
            positions.progress_frames > 0,
            "the stream sends progress frames"
        );
    }
}

/// A validator with `enable-validator-rpc` streams checkpoints to requests
/// that accept `executed` data as soon as it builds them, before it
/// has a certified copy: frames have no quorum signature, carry the
/// checkpoint's transactions, match the checkpoint the network certifies,
/// and continue without a gap across an epoch change, which rebuilds the
/// validator's checkpoint service and delays the epoch's last checkpoint until
/// it executes. Other requests get what the validator can serve at their
/// finality level.
#[sim_test]
async fn validator_streams_locally_built_checkpoints() {
    // Enabling the server takes a restart; the other validators keep
    // certifying checkpoints, and serving them to the fullnode, meanwhile.
    let cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        // The final comparison reads checkpoints from the previous epoch.
        .disable_fullnode_pruning()
        .build()
        .await;
    let sender = cluster.get_address_0();

    let (address, mut checkpoints) = restart_with_validator_rpc(&cluster, None).await;

    let transaction_digest = transfer_self(&cluster, sender).await.digest().to_owned();

    // Stream checkpoints through the one that includes the transfer.
    let mut streamed = Vec::new();
    loop {
        let checkpoint = next_locally_built_checkpoint(&mut checkpoints, &mut streamed).await;
        if checkpoint
            .transactions
            .iter()
            .any(|transaction| transaction.digest() == transaction_digest)
        {
            break;
        }
    }

    assert_validator_finality_levels(address).await;
    // Every checkpoint up to the fullnode's tip after the epoch change is
    // buffered in the stream; read past it into the new epoch.
    cluster.trigger_reconfiguration().await;
    let tip_after_reconfiguration = super::fullnode_highest_executed(&cluster);
    while streamed.last().unwrap().0 <= tip_after_reconfiguration {
        next_locally_built_checkpoint(&mut checkpoints, &mut streamed).await;
    }

    // Every streamed checkpoint is the one the network certifies.
    let mut ledger = LedgerServiceClient::connect(cluster.rpc_url().to_owned())
        .await
        .unwrap();
    for (sequence_number, digest) in streamed {
        let certified = loop {
            match ledger
                .get_checkpoint(
                    v2::GetCheckpointRequest::by_sequence_number(sequence_number)
                        .with_read_mask(FieldMask::from_paths(["digest"])),
                )
                .await
            {
                Ok(response) => break response.into_inner().checkpoint.unwrap(),
                Err(status) if status.code() == tonic::Code::NotFound => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(status) => panic!("get_checkpoint({sequence_number}) failed: {status}"),
            }
        };
        assert_eq!(certified.digest(), digest);
    }
}

/// Subscribes to the locally built checkpoints of the validator serving
/// `address`.
async fn subscribe_locally_built_checkpoints(
    address: SocketAddr,
) -> tonic::Streaming<v2::SubscribeCheckpointsResponse> {
    let mut client = SubscriptionServiceClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    let mut request = SubscribeCheckpointsRequest::default();
    request.read_mask = Some(FieldMask::from_paths([
        "sequence_number",
        "digest",
        "signature",
        "transactions.digest",
    ]));
    client
        .subscribe_checkpoints(at_finality_level(request, "executed"))
        .await
        .unwrap()
        .into_inner()
}

/// `message` sent with `x-sui-finality-level: level`.
fn at_finality_level<T>(message: T, level: &str) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .insert(sui_rpc_api::X_SUI_FINALITY_LEVEL, level.parse().unwrap());
    request
}

/// Checks what the validator serving `address` answers:
/// - `certified` (default) reads committed state (`CommittedCache`) and carries
///   `x-sui-checkpoint-height`, honoring `x-sui-min-checkpoint`;
/// - `executed` reads live state without `x-sui-checkpoint-height`;
/// - `GetTransaction` is refused `no_rpc_indexes`;
/// - `SubscribeCheckpoints` is refused `uncertified_live_state` at `certified` finality, and
///   honors `x-sui-min-checkpoint` at `executed` finality;
/// - malformed or duplicate `x-sui-finality-level` is rejected with `INVALID_ARGUMENT`.
async fn assert_validator_finality_levels(address: SocketAddr) {
    let mut ledger = LedgerServiceClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    let mut subscriptions = SubscriptionServiceClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    let height = sui_rpc::headers::X_SUI_CHECKPOINT_HEIGHT;
    let min_checkpoint = sui_rpc_api::monotonic_read::X_SUI_MIN_CHECKPOINT;

    let service_info = ledger
        .get_service_info(v2::GetServiceInfoRequest::default())
        .await
        .unwrap();
    assert!(service_info.metadata().contains_key(height));

    let system_state = || {
        let mut request = v2::GetObjectRequest::default();
        request.object_id = Some("0x5".to_owned());
        request
    };
    // Certified `GetObject` succeeds on a validator (reads `CommittedCache`) and stamps `H_commit`.
    let mut certified_req = tonic::Request::new(system_state());
    certified_req
        .metadata_mut()
        .insert(min_checkpoint, "0".parse().unwrap());
    let certified = ledger.get_object(certified_req).await.unwrap();
    let stamped: u64 = certified
        .metadata()
        .get(height)
        .expect("certified validator GetObject carries x-sui-checkpoint-height")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();

    // Validator honors `x-sui-min-checkpoint`: an unreachable floor is refused as retryable.
    let mut unreachable_req = tonic::Request::new(system_state());
    unreachable_req.metadata_mut().insert(
        min_checkpoint,
        (stamped + 1_000).to_string().parse().unwrap(),
    );
    let refused = ledger
        .get_object(unreachable_req)
        .await
        .expect_err("unreachable floor refused on validator");
    assert_eq!(refused.code(), tonic::Code::Unavailable);
    let error_info = super::error_info(&refused.rpc_status());
    assert_eq!(
        error_info.reason,
        v2::ErrorReason::AboveLatestAvailable.as_str_name()
    );
    assert_eq!(error_info.metadata["bound"], "min_checkpoint");

    // Executed `GetObject` succeeds (with or without `x-sui-min-checkpoint`) and omits the stamp.
    let mut live_req = at_finality_level(system_state(), "executed");
    live_req
        .metadata_mut()
        .insert(min_checkpoint, "0".parse().unwrap());
    let live = ledger.get_object(live_req).await.unwrap();
    assert!(!live.metadata().contains_key(height));

    // `GetTransaction` is refused `no_rpc_indexes` on validators.
    let tx_refusal = ledger
        .get_transaction(v2::GetTransactionRequest::new(&sui_sdk_types::Digest::new(
            [0; 32],
        )))
        .await
        .expect_err("GetTransaction is refused on validators");
    assert_eq!(tx_refusal.code(), tonic::Code::Unimplemented);
    let error_info = super::error_info(&tx_refusal.rpc_status());
    assert_eq!(
        error_info.reason,
        v2::ErrorReason::NotServedHere.as_str_name()
    );
    assert_eq!(error_info.metadata["cause"], "no_rpc_indexes");

    // Subscriptions on a validator require `x-sui-finality-level: executed`.
    let sub_refusal = subscriptions
        .subscribe_checkpoints(SubscribeCheckpointsRequest::default())
        .await
        .expect_err("certified subscription is refused on validator");
    assert_eq!(sub_refusal.code(), tonic::Code::Unimplemented);
    let error_info = super::error_info(&sub_refusal.rpc_status());
    assert_eq!(
        error_info.reason,
        v2::ErrorReason::NotServedHere.as_str_name()
    );
    assert_eq!(error_info.metadata["cause"], "uncertified_live_state");

    // Executed subscription with `x-sui-min-checkpoint` succeeds and carries no height header.
    let mut sub_req = at_finality_level(SubscribeCheckpointsRequest::default(), "executed");
    sub_req
        .metadata_mut()
        .insert(min_checkpoint, "0".parse().unwrap());
    let sub = subscriptions.subscribe_checkpoints(sub_req).await.unwrap();
    assert!(!sub.metadata().contains_key(height));

    // Duplicate `x-sui-finality-level` header is rejected with `INVALID_ARGUMENT`.
    let mut dup_req = at_finality_level(v2::GetServiceInfoRequest::default(), "certified");
    dup_req.metadata_mut().append(
        sui_rpc_api::X_SUI_FINALITY_LEVEL,
        "executed".parse().unwrap(),
    );
    let dup_err = ledger
        .get_service_info(dup_req)
        .await
        .expect_err("duplicate x-sui-finality-level must fail");
    assert_eq!(dup_err.code(), tonic::Code::InvalidArgument);

    let mut checkpoint = v2::GetCheckpointRequest::default();
    checkpoint.read_mask = Some(FieldMask::from_paths(["sequence_number", "contents"]));
    let contents = ledger
        .get_checkpoint(checkpoint)
        .await
        .unwrap()
        .into_inner()
        .checkpoint
        .unwrap();
    assert!(contents.contents.is_some());
}

/// Receives the next checkpoint of a validator's locally built checkpoint
/// stream. Checks that it has no quorum signature and directly follows the last
/// checkpoint in `streamed`, to which it appends `(sequence number, digest)`.
async fn next_locally_built_checkpoint(
    checkpoints: &mut tonic::Streaming<v2::SubscribeCheckpointsResponse>,
    streamed: &mut Vec<(u64, String)>,
) -> v2::Checkpoint {
    let checkpoint = tokio::time::timeout(Duration::from_secs(60), checkpoints.next())
        .await
        .expect("validator streams checkpoints")
        .expect("stream open")
        .unwrap()
        .checkpoint
        .expect("unfiltered frames carry a checkpoint");
    let sequence_number = checkpoint.sequence_number();
    if let Some((last, _)) = streamed.last() {
        assert_eq!(sequence_number, last + 1);
    }
    assert!(
        checkpoint.signature.is_none(),
        "a locally built checkpoint has no quorum signature"
    );
    streamed.push((sequence_number, checkpoint.digest().to_owned()));
    checkpoint
}

/// Checks that a validator executed-level watermark carries a checkpoint-start
/// `Boundary` cursor and returns its covered checkpoint bound.
fn assert_executed_boundary_watermark(watermark: &v2::Watermark, is_event: bool) -> u64 {
    let covered = watermark
        .checkpoint
        .expect("executed watermark carries covered checkpoint");
    let position = watermark
        .cursor_position
        .as_ref()
        .expect("executed watermark carries cursor_position");
    assert_eq!(position.checkpoint, Some(covered + 1));
    assert_eq!(position.transaction_index, Some(0));
    if is_event {
        assert_eq!(position.event_index, Some(0));
    } else {
        assert_eq!(position.event_index, None);
    }
    let token = CursorToken::decode(watermark.cursor.as_ref().expect("watermark cursor")).unwrap();
    assert_eq!(token.kind, CursorKind::Boundary);
    assert_eq!(token.position.public_position().checkpoint, covered + 1);
    assert_eq!(token.position.public_position().transaction_index, 0);
    assert_eq!(token.position.public_position().event_index, 0);
    covered
}

/// Restarts the first validator with `enable-validator-rpc` enabled and waits
/// until it catches up and streams a locally built checkpoint ahead of
/// certification.
async fn restart_with_validator_rpc(
    cluster: &TestCluster,
    watermark_interval: Option<u32>,
) -> (
    SocketAddr,
    tonic::Streaming<v2::SubscribeCheckpointsResponse>,
) {
    let validator = cluster.swarm.validator_nodes().next().unwrap();
    let address = {
        let ip = validator
            .config()
            .network_address
            .to_socket_addr()
            .unwrap()
            .ip();
        SocketAddr::new(ip, local_ip_utils::get_available_port(&ip.to_string()))
    };
    validator.stop();
    validator.config().rpc = Some(sui_config::RpcConfig {
        enable_validator_rpc: Some(true),
        http_address: Some(address),
        subscription_watermark_interval: watermark_interval,
        ..Default::default()
    });
    if cfg!(msim) {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    validator.start().await.unwrap();

    // Right after the restart the validator's checkpoint builder is still
    // catching up: it builds checkpoints after they are certified and may skip
    // some, which closes the stream. Reconnect, as a client would, until a
    // checkpoint arrives before the validator has certified it.
    let checkpoints = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let mut checkpoints = subscribe_locally_built_checkpoints(address).await;
            while let Some(Ok(frame)) = checkpoints.next().await {
                let sequence_number = frame
                    .checkpoint
                    .expect("unfiltered frames carry a checkpoint")
                    .sequence_number();
                let certified = validator.get_node_handle().unwrap().with(|node| {
                    node.state()
                        .get_checkpoint_store()
                        .get_checkpoint_by_sequence_number(sequence_number)
                        .unwrap()
                        .is_some()
                });
                if !certified {
                    return checkpoints;
                }
            }
        }
    })
    .await
    .expect("a checkpoint arrives before the validator certifies it");

    (address, checkpoints)
}

fn advance_executed_watermark(last: &mut u64, watermark: &v2::Watermark, is_event: bool) -> u64 {
    let wm = assert_executed_boundary_watermark(watermark, is_event);
    assert!(wm >= *last, "watermark regressed: {} -> {wm}", *last);
    *last = wm;
    wm
}

/// A validator with `enable-validator-rpc` streams `SubscribeTransactions` and
/// `SubscribeEvents` at `executed` finality as each transaction executes,
/// before its checkpoint is locally built: frames carry the pre-assigned
/// checkpoint (matching the final certified checkpoint), leave
/// `transaction_index` and `timestamp` unset, render objects/balance changes/
/// event JSON from execution state, allow chaining dependent transactions
/// directly from streamed outputs, carry monotonically advancing
/// checkpoint-boundary watermarks, and continue across an epoch change.
#[sim_test]
async fn validator_streams_executed_transactions_and_events() {
    let cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .disable_fullnode_pruning()
        .build()
        .await;
    let sender = cluster.get_address_0();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/rpc/data/ledger_history/event/emit_test_event");
    let (pkg, _) = super::publish_package(&cluster, sender, path).await;
    let module = format!("{}::emit_test_event", pkg.to_canonical_string(true));

    let validator = cluster.swarm.validator_nodes().next().unwrap();
    let (address, _checkpoints) = restart_with_validator_rpc(&cluster, Some(1)).await;
    let is_locally_built = |cp: u64| {
        validator.get_node_handle().unwrap().with(|node| {
            node.state()
                .get_checkpoint_store()
                .get_locally_computed_checkpoint(cp)
                .unwrap()
                .is_some()
        })
    };

    let mut client = SubscriptionServiceClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    let mut tx_request = v2::SubscribeTransactionsRequest::default();
    tx_request.read_mask = Some(FieldMask::from_paths([
        "digest",
        "checkpoint",
        "timestamp",
        "transaction_index",
        "effects.status",
        "events.events.event_type",
        "events.events.json",
        "objects.objects.object_id",
        "objects.objects.version",
        "objects.objects.digest",
        "balance_changes",
    ]));
    tx_request.filter = Some(sender_tx_filter(sender, false));
    let mut transactions = client
        .subscribe_transactions(at_finality_level(tx_request, "executed"))
        .await
        .unwrap()
        .into_inner();

    let mut ev_request = v2::SubscribeEventsRequest::default();
    ev_request.read_mask = Some(FieldMask::from_paths([
        "checkpoint",
        "transaction_digest",
        "transaction_index",
        "event_index",
        "event_type",
        "json",
    ]));
    ev_request.filter = Some(emit_module_event_filter(&module));
    let mut events = client
        .subscribe_events(at_finality_level(ev_request, "executed"))
        .await
        .unwrap()
        .into_inner();

    // Wait for both initial checkpoint-boundary progress frames before
    // submitting transactions so every submitted tx lands at or after entry.
    let tx_start = tokio::time::timeout(Duration::from_secs(60), transactions.next())
        .await
        .expect("initial tx progress frame")
        .expect("tx stream open")
        .unwrap();
    assert!(tx_start.transaction.is_none());
    let tx_start_cursor = tx_start
        .watermark
        .as_ref()
        .and_then(|w| w.cursor.clone())
        .expect("initial tx start cursor");
    let mut last_tx_wm =
        assert_executed_boundary_watermark(tx_start.watermark.as_ref().unwrap(), false);

    let ev_start = tokio::time::timeout(Duration::from_secs(60), events.next())
        .await
        .expect("initial event progress frame")
        .expect("event stream open")
        .unwrap();
    assert!(ev_start.event.is_none());
    let ev_start_cursor = ev_start
        .watermark
        .as_ref()
        .and_then(|w| w.cursor.clone())
        .expect("initial event start cursor");
    let mut last_ev_wm =
        assert_executed_boundary_watermark(ev_start.watermark.as_ref().unwrap(), true);
    let emit_two_events_ptb = || {
        let mut builder = ProgrammableTransactionBuilder::new();
        for _ in 0..2 {
            builder.programmable_move_call(
                pkg,
                move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
                move_core_types::identifier::Identifier::new("emit_test_event").unwrap(),
                vec![],
                vec![],
            );
        }
        builder
    };

    // Submit transactions sequentially (each spends the gas coin produced by
    // the previous validator-streamed tx without waiting for fullnode sync)
    // while reading both streams concurrently. Verify at least one transaction
    // and its events arrive before the validator has locally built their
    // checkpoint.
    let mut observed_tx_before_checkpoint = false;
    let mut observed_ev_before_checkpoint = false;
    let mut submitted_digests_and_cps = Vec::new();
    let mut gas = gas_object(&cluster, sender).await;

    for attempt in 0..6 {
        let submit_fut = submit_programmable_with_gas(&cluster, sender, gas, emit_two_events_ptb());
        let tx_recv_fut = async {
            loop {
                let frame = tokio::time::timeout(Duration::from_secs(60), transactions.next())
                    .await
                    .expect("validator streams executed transaction")
                    .expect("tx stream open")
                    .unwrap();
                let wm = advance_executed_watermark(
                    &mut last_tx_wm,
                    frame.watermark.as_ref().unwrap(),
                    false,
                );
                if let Some(tx) = frame.transaction {
                    let cp = tx.checkpoint.expect("executed tx carries checkpoint");
                    return (tx, wm, !is_locally_built(cp));
                }
            }
        };
        let ev_recv_fut = async {
            let mut pair = Vec::with_capacity(2);
            let mut before_cp = false;
            while pair.len() < 2 {
                let frame = tokio::time::timeout(Duration::from_secs(60), events.next())
                    .await
                    .expect("validator streams executed events")
                    .expect("event stream open")
                    .unwrap();
                let wm = advance_executed_watermark(
                    &mut last_ev_wm,
                    frame.watermark.as_ref().unwrap(),
                    true,
                );
                if let Some(ev) = frame.event {
                    let cp = ev.checkpoint.expect("executed event carries checkpoint");
                    before_cp |= !is_locally_built(cp);
                    pair.push((ev, wm));
                }
            }
            (pair, before_cp)
        };
        let (digest, (tx, tx_wm, tx_before_cp), (ev_pair, ev_before_cp)) =
            tokio::join!(submit_fut, tx_recv_fut, ev_recv_fut);

        let cp = tx.checkpoint.unwrap();
        assert_eq!(tx.digest(), digest);
        assert_eq!(tx.timestamp, None);
        assert_eq!(tx.transaction_index, None);
        assert!(tx.effects.is_some());
        assert!(!tx.balance_changes.is_empty());
        assert!(!object_keys(&tx).is_empty());
        assert!(
            tx_wm < cp,
            "in-flight tx frame watermark {tx_wm} must trail tx checkpoint {cp}"
        );

        assert_eq!(ev_pair.len(), 2);
        for (expected_idx, (ev, ev_wm)) in ev_pair.iter().enumerate() {
            assert_eq!(ev.checkpoint, Some(cp));
            assert_eq!(ev.transaction_digest.as_deref(), Some(digest.as_str()));
            assert_eq!(ev.transaction_index, None);
            assert_eq!(ev.event_index, Some(expected_idx as u32));
            assert!(ev.json.is_some());
            assert!(*ev_wm < cp);
        }

        // Advance `gas` straight from the streamed output object so the next
        // transaction causally depends on this one without waiting for fullnode
        // state sync.
        let gas_id_str = gas.0.to_canonical_string(true);
        let updated_gas = tx
            .objects
            .as_ref()
            .unwrap()
            .objects
            .iter()
            .filter(|o| o.object_id.as_deref() == Some(gas_id_str.as_str()))
            .max_by_key(|o| o.version.unwrap_or(0))
            .expect("updated gas coin in streamed object set");
        gas = (
            gas.0,
            sui_types::base_types::SequenceNumber::from_u64(updated_gas.version.unwrap()),
            updated_gas.digest.as_deref().unwrap().parse().unwrap(),
        );

        observed_tx_before_checkpoint |= tx_before_cp;
        observed_ev_before_checkpoint |= ev_before_cp;
        submitted_digests_and_cps.push((digest.clone(), cp));

        if attempt >= 1 && observed_tx_before_checkpoint && observed_ev_before_checkpoint {
            break;
        }
    }

    assert!(
        observed_tx_before_checkpoint,
        "expected at least one executed transaction to stream before its checkpoint was locally built"
    );
    assert!(
        observed_ev_before_checkpoint,
        "expected at least one executed event to stream before its checkpoint was locally built"
    );

    // Watermarks advance past the last submitted transaction's checkpoint once
    // that checkpoint completes.
    let target_cp = submitted_digests_and_cps.last().unwrap().1;
    while last_tx_wm < target_cp {
        let frame = tokio::time::timeout(Duration::from_secs(60), transactions.next())
            .await
            .expect("tx watermark advances past target checkpoint")
            .expect("tx stream open")
            .unwrap();
        advance_executed_watermark(&mut last_tx_wm, frame.watermark.as_ref().unwrap(), false);
    }
    while last_ev_wm < target_cp {
        let frame = tokio::time::timeout(Duration::from_secs(60), events.next())
            .await
            .expect("event watermark advances past target checkpoint")
            .expect("event stream open")
            .unwrap();
        advance_executed_watermark(&mut last_ev_wm, frame.watermark.as_ref().unwrap(), true);
    }
    // Both streams survive an epoch change and deliver transactions/events in
    // the new epoch.
    cluster.trigger_reconfiguration().await;
    let post_reconfig_tx = execute_programmable(&cluster, sender, emit_two_events_ptb()).await;
    let post_reconfig_digest = post_reconfig_tx.digest().to_owned();
    let post_reconfig_cp = post_reconfig_tx.checkpoint.expect("fullnode tx checkpoint");

    loop {
        let frame = tokio::time::timeout(Duration::from_secs(60), transactions.next())
            .await
            .expect("post-reconfig tx delivered")
            .expect("tx stream open")
            .unwrap();
        advance_executed_watermark(&mut last_tx_wm, frame.watermark.as_ref().unwrap(), false);
        if let Some(tx) = frame.transaction
            && tx.digest() == post_reconfig_digest
        {
            assert_eq!(tx.checkpoint, Some(post_reconfig_cp));
            assert_eq!(tx.transaction_index, None);
            assert_eq!(tx.timestamp, None);
            break;
        }
    }
    let mut post_reconfig_events = Vec::new();
    while post_reconfig_events.len() < 2 {
        let frame = tokio::time::timeout(Duration::from_secs(60), events.next())
            .await
            .expect("post-reconfig events delivered")
            .expect("event stream open")
            .unwrap();
        advance_executed_watermark(&mut last_ev_wm, frame.watermark.as_ref().unwrap(), true);
        if let Some(ev) = frame.event
            && ev.transaction_digest.as_deref() == Some(post_reconfig_digest.as_str())
        {
            assert_eq!(ev.checkpoint, Some(post_reconfig_cp));
            assert_eq!(ev.transaction_index, None);
            post_reconfig_events.push(ev.event_index.unwrap());
        }
    }
    assert_eq!(post_reconfig_events, vec![0, 1]);

    // Every pre-assigned checkpoint matches the certified checkpoint on the fullnode.
    let mut ledger = LedgerServiceClient::connect(cluster.rpc_url().to_owned())
        .await
        .unwrap();
    for (digest, expected_cp) in &submitted_digests_and_cps {
        let certified_cp = loop {
            let mut request = v2::GetTransactionRequest::default();
            request.digest = Some(digest.clone());
            request.read_mask = Some(FieldMask::from_paths(["checkpoint"]));
            match ledger.get_transaction(request).await {
                Ok(resp) => {
                    if let Some(cp) = resp.into_inner().transaction().checkpoint {
                        break cp;
                    }
                }
                Err(status) if status.code() == tonic::Code::NotFound => {}
                Err(status) => panic!("get_transaction({digest}) failed: {status}"),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(certified_cp, *expected_cp);
    }

    // Watermark cursors emitted by the validator's executed streams resume
    // cleanly against the fullnode's ListTransactions / ListEvents APIs and
    // return every submitted transaction and event without gaps.
    let expected_digests: Vec<String> = submitted_digests_and_cps
        .iter()
        .map(|(d, _)| d.clone())
        .chain(std::iter::once(post_reconfig_digest.clone()))
        .collect();
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let mut options = v2::QueryOptions::default();
            options.limit = Some(100);
            options.after = Some(tx_start_cursor.clone());
            let mut request = v2::ListTransactionsRequest::default();
            request.read_mask = Some(FieldMask::from_paths(["digest"]));
            request.filter = Some(sender_tx_filter(sender, false));
            request.options = Some(options);
            if let Ok(resp) = ledger.list_transactions(request).await {
                let mut stream = resp.into_inner();
                let mut listed = Vec::new();
                while let Ok(Some(item)) = stream.message().await {
                    if let Some(digest) = item.transaction.and_then(|tx| tx.digest) {
                        listed.push(digest);
                    }
                }
                if expected_digests.iter().all(|d| listed.contains(d)) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("validator executed tx cursor resumes via fullnode ListTransactions");

    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let mut options = v2::QueryOptions::default();
            options.limit = Some(100);
            options.after = Some(ev_start_cursor.clone());
            let mut request = v2::ListEventsRequest::default();
            request.read_mask = Some(FieldMask::from_paths(["transaction_digest", "event_index"]));
            request.filter = Some(emit_module_event_filter(&module));
            request.options = Some(options);
            if let Ok(resp) = ledger.list_events(request).await {
                let mut stream = resp.into_inner();
                let mut listed = Vec::new();
                while let Ok(Some(item)) = stream.message().await {
                    if let Some(ev) = item.event {
                        listed.push((ev.transaction_digest.unwrap(), ev.event_index.unwrap()));
                    }
                }
                if expected_digests
                    .iter()
                    .all(|d| listed.contains(&(d.clone(), 0)) && listed.contains(&(d.clone(), 1)))
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("validator executed event cursor resumes via fullnode ListEvents");
}
