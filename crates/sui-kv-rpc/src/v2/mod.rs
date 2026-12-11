// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use sui_rpc::proto::sui::rpc::v2::{
    BatchGetObjectsRequest, BatchGetObjectsResponse, BatchGetTransactionsRequest,
    BatchGetTransactionsResponse, GetCheckpointRequest, GetCheckpointResponse, GetEpochRequest,
    GetEpochResponse, GetObjectRequest, GetObjectResponse, GetProtocolConfigRequest,
    GetProtocolConfigResponse, GetServiceInfoRequest, GetServiceInfoResponse,
    GetTransactionRequest, GetTransactionResponse, ListCheckpointsRequest, ListCheckpointsResponse,
    ListEventsRequest, ListEventsResponse, ListObjectVersionsRequest, ListObjectVersionsResponse,
    ListTransactionsRequest, ListTransactionsResponse, ledger_service_server::LedgerService,
};
use sui_rpc_api::RequestSummary;
use sui_rpc_api::proto::timestamp_ms_to_proto;
use sui_rpc_api::{NotServedHereCause, not_served_here};
use sui_types::digests::CheckpointDigest;
use tonic::codegen::BoxStream;

use crate::KvRpcServer;
use crate::admission::AdmittedView;
use crate::operation::OperationSpec;
use crate::served_height::ServedHeight;

pub(crate) mod get_checkpoint;
mod get_epoch;
mod get_object;
pub(crate) mod get_protocol_config;
pub(crate) mod get_transaction;
pub(crate) mod list_checkpoints;
mod list_events;
mod list_object_versions;
pub(crate) mod list_transactions;
pub(crate) mod move_package_service;
#[cfg(test)]
mod resume_tests;
mod transaction_execution_service;

#[tonic::async_trait]
impl LedgerService for KvRpcServer {
    async fn get_service_info(
        &self,
        request: tonic::Request<GetServiceInfoRequest>,
    ) -> Result<tonic::Response<GetServiceInfoResponse>, tonic::Status> {
        // Unavailable only before the replica's first served watermarks, while `/health` reports
        // it not ready. `GetServiceInfo` reads every pipeline, so its watermark is the lowest.
        let watermark = AdmittedView::of(&request)?;
        let mut message = GetServiceInfoResponse::default();
        message.chain_id = Some(CheckpointDigest::new(*self.chain_id.as_bytes()).base58_encode());
        message.chain = Some(self.chain_id.chain().as_str().into());
        message.epoch = Some(watermark.epoch);
        message.checkpoint_height = Some(watermark.checkpoint);
        message.timestamp = Some(timestamp_ms_to_proto(watermark.timestamp_ms));
        message.lowest_available_checkpoint = Some(0);
        message.lowest_available_checkpoint_objects = Some(0);
        message.server = self.server_version.as_ref().map(ToString::to_string);
        Ok(tonic::Response::new(message))
    }

    async fn get_object(
        &self,
        request: tonic::Request<GetObjectRequest>,
    ) -> Result<tonic::Response<GetObjectResponse>, tonic::Status> {
        get_object::get_object(self, request)
            .await
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn batch_get_objects(
        &self,
        request: tonic::Request<BatchGetObjectsRequest>,
    ) -> Result<tonic::Response<BatchGetObjectsResponse>, tonic::Status> {
        let summary = RequestSummary::batch(request.get_ref().requests.len());
        get_object::batch_get_objects(self, request)
            .await
            .map(|response| summary.attach(tonic::Response::new(response)))
            .map_err(Into::into)
    }

    async fn list_object_versions(
        &self,
        request: tonic::Request<ListObjectVersionsRequest>,
    ) -> Result<tonic::Response<BoxStream<ListObjectVersionsResponse>>, tonic::Status> {
        let summary = RequestSummary::list(
            request.get_ref().start_checkpoint,
            request.get_ref().end_checkpoint,
        );
        self.serve_stream(
            OperationSpec::new(
                list_object_versions::OPERATION,
                self.ledger_history.list_object_versions().timeout,
            ),
            list_object_versions::list_object_versions(self, request),
        )
        .await
        .map(|response| summary.attach(response))
    }

    async fn get_transaction(
        &self,
        request: tonic::Request<GetTransactionRequest>,
    ) -> Result<tonic::Response<GetTransactionResponse>, tonic::Status> {
        let height = ServedHeight::of(&request)?;
        get_transaction::get_transaction(
            self.limited_client("GetTransaction", Some(height)),
            &self.stages,
            height,
            request.into_inner(),
            &self.package_resolver,
        )
        .await
        .map(tonic::Response::new)
        .map_err(Into::into)
    }

    async fn batch_get_transactions(
        &self,
        request: tonic::Request<BatchGetTransactionsRequest>,
    ) -> Result<tonic::Response<BatchGetTransactionsResponse>, tonic::Status> {
        let summary = RequestSummary::batch(request.get_ref().digests.len());
        let height = ServedHeight::of(&request)?;
        get_transaction::batch_get_transactions(
            self.limited_client("BatchGetTransactions", Some(height)),
            &self.stages,
            height,
            request.into_inner(),
            &self.package_resolver,
        )
        .await
        .map(|response| summary.attach(tonic::Response::new(response)))
        .map_err(Into::into)
    }

    async fn get_checkpoint(
        &self,
        request: tonic::Request<GetCheckpointRequest>,
    ) -> Result<tonic::Response<GetCheckpointResponse>, tonic::Status> {
        let summary = RequestSummary::get_checkpoint(request.get_ref());
        let height = ServedHeight::of(&request)?;
        get_checkpoint::get_checkpoint(
            self.limited_client("GetCheckpoint", Some(height)),
            &self.stages,
            height,
            request.into_inner(),
            &self.package_resolver,
        )
        .await
        .map(|response| summary.attach(tonic::Response::new(response)))
        .map_err(Into::into)
    }

    async fn get_epoch(
        &self,
        request: tonic::Request<GetEpochRequest>,
    ) -> Result<tonic::Response<GetEpochResponse>, tonic::Status> {
        let height = ServedHeight::of(&request)?;
        get_epoch::get_epoch(
            self.limited_client("GetEpoch", Some(height)),
            self.alpha_features,
            self.chain_id.chain(),
            height,
            request.into_inner(),
        )
        .await
        .map(tonic::Response::new)
        .map_err(Into::into)
    }

    async fn get_protocol_config(
        &self,
        request: tonic::Request<GetProtocolConfigRequest>,
    ) -> Result<tonic::Response<GetProtocolConfigResponse>, tonic::Status> {
        if !self.alpha_features.protocol_configs_v2 {
            return Err(not_served_here(
                NotServedHereCause::DisabledByConfig,
                "GetProtocolConfig is not enabled on this instance",
            )
            .into());
        }
        let height = ServedHeight::of(&request)?;
        get_protocol_config::get_protocol_config(
            self.limited_client("GetProtocolConfig", Some(height)),
            height,
            request.into_inner(),
        )
        .await
        .map(tonic::Response::new)
        .map_err(Into::into)
    }

    // The list RPC hard timeout covers both computation and response delivery.
    // Expiry drops the stream with `DeadlineExceeded` without emitting a
    // terminal resume-cursor frame, so a client can resume only from the last
    // `Watermark` it retained.
    async fn list_checkpoints(
        &self,
        request: tonic::Request<ListCheckpointsRequest>,
    ) -> Result<tonic::Response<BoxStream<ListCheckpointsResponse>>, tonic::Status> {
        let summary = RequestSummary::list(
            request.get_ref().start_checkpoint,
            request.get_ref().end_checkpoint,
        );
        self.serve_query_stream(
            OperationSpec::new(
                "list_checkpoints",
                self.ledger_history.list_checkpoints().timeout,
            ),
            request,
            list_checkpoints::list_checkpoints,
        )
        .await
        .map(|response| summary.attach(response))
    }

    async fn list_transactions(
        &self,
        request: tonic::Request<ListTransactionsRequest>,
    ) -> Result<tonic::Response<BoxStream<ListTransactionsResponse>>, tonic::Status> {
        let summary = RequestSummary::list(
            request.get_ref().start_checkpoint,
            request.get_ref().end_checkpoint,
        );
        self.serve_query_stream(
            OperationSpec::new(
                "list_transactions",
                self.ledger_history.list_transactions().timeout,
            ),
            request,
            list_transactions::list_transactions,
        )
        .await
        .map(|response| summary.attach(response))
    }

    async fn list_events(
        &self,
        request: tonic::Request<ListEventsRequest>,
    ) -> Result<tonic::Response<BoxStream<ListEventsResponse>>, tonic::Status> {
        let summary = RequestSummary::list(
            request.get_ref().start_checkpoint,
            request.get_ref().end_checkpoint,
        );
        self.serve_query_stream(
            OperationSpec::new("list_events", self.ledger_history.list_events().timeout),
            request,
            list_events::list_events,
        )
        .await
        .map(|response| summary.attach(response))
    }
}

#[cfg(test)]
pub(crate) mod test_utils {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use move_core_types::account_address::AccountAddress;
    use move_core_types::identifier::Identifier;
    use move_core_types::language_storage::StructTag;
    use prometheus::Registry;
    use prometheus::proto::{Counter, Histogram, MetricFamily};
    use sui_indexer_alt_framework_store_traits::CommitterWatermark;
    use sui_kvstore::BigTableClient as InnerBigTableClient;
    use sui_kvstore::ObjectStatus;
    use sui_kvstore::tables::object_versions_by_checkpoint;
    use sui_kvstore::tables::objects;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_package_resolver::PackageStore;
    use sui_package_resolver::Resolver;
    use sui_rpc::proto::sui::rpc::v2::EventFilter;
    use sui_rpc::proto::sui::rpc::v2::EventLiteral;
    use sui_rpc::proto::sui::rpc::v2::EventTerm;
    use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
    use sui_rpc::proto::sui::rpc::v2::Ordering;
    use sui_rpc::proto::sui::rpc::v2::QueryOptions;
    use sui_rpc::proto::sui::rpc::v2::SenderFilter;
    use sui_rpc::proto::sui::rpc::v2::TransactionFilter;
    use sui_rpc::proto::sui::rpc::v2::TransactionLiteral;
    use sui_rpc::proto::sui::rpc::v2::TransactionTerm;
    use sui_rpc::proto::sui::rpc::v2::event_literal;
    use sui_rpc::proto::sui::rpc::v2::transaction_literal;
    use sui_types::SUI_FRAMEWORK_ADDRESS;
    use sui_types::address_alias::AddressAliases;
    use sui_types::address_alias::address_aliases_object_id;
    use sui_types::balance_change::derive_balance_changes_2;
    use sui_types::base_types::{ObjectID, SequenceNumber, SuiAddress};
    use sui_types::collection_types::VecSet;
    use sui_types::digests::ChainIdentifier;
    use sui_types::digests::TransactionDigest;
    use sui_types::full_checkpoint_content::Checkpoint;
    use sui_types::id::UID;
    use sui_types::object::{MoveObject, Object, Owner};
    use sui_types::storage::{ObjectKey, get_transaction_object_set};
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    use crate::AlphaFeatures;
    use crate::KvRpcConfig;
    use crate::KvRpcMetrics;
    use crate::KvRpcServer;
    use crate::LedgerHistoryConfig;
    use crate::LedgerHistoryMethodConfig;
    use crate::PackageResolver;
    use crate::StageConfig;
    use crate::StagesConfig;
    use crate::WatermarkSource;
    use crate::bigtable_client::BigTableClient;
    use crate::operation::QueryContext;
    use crate::package_store::BigTablePackageStore;
    use crate::served_height::ServedHeight;

    /// A served height above every checkpoint and epoch, for tests of what a handler serves
    /// rather than of where the served height cuts it off.
    pub(crate) const UNBOUNDED_SERVED_HEIGHT: ServedHeight = ServedHeight {
        checkpoint: u64::MAX,
        epoch: u64::MAX,
    };

    /// The alpha features of a replica that serves object reads from `objects_v2` and the version
    /// index, and nothing else alpha.
    pub(crate) const OBJECTS_V2: AlphaFeatures = AlphaFeatures {
        protocol_configs_v2: false,
        objects_v2: true,
    };

    /// A package resolver with no packages, for tests that render no Move values.
    pub(crate) fn empty_package_resolver() -> PackageResolver {
        struct EmptyPackageStore;

        #[async_trait::async_trait]
        impl PackageStore for EmptyPackageStore {
            async fn fetch(
                &self,
                id: AccountAddress,
            ) -> sui_package_resolver::Result<Arc<sui_package_resolver::Package>> {
                Err(sui_package_resolver::error::Error::PackageNotFound(id))
            }
        }

        let store: Arc<dyn PackageStore> = Arc::new(EmptyPackageStore);
        Arc::new(Resolver::new(store))
    }

    pub(crate) fn two_transaction_object_checkpoint() -> Checkpoint {
        TestCheckpointBuilder::new(0)
            .start_transaction(0)
            .create_owned_object(10)
            .finish_transaction()
            .start_transaction(0)
            .create_owned_object(11)
            .finish_transaction()
            .build_checkpoint()
    }

    pub(crate) fn kv_transaction_data(
        checkpoint: &Checkpoint,
        index: usize,
    ) -> sui_kvstore::TransactionData {
        let transaction = &checkpoint.transactions[index];
        sui_kvstore::TransactionData {
            digest: transaction.transaction.digest(),
            transaction_data: Some(transaction.transaction.clone()),
            signatures: Some(transaction.signatures.clone()),
            effects: Some(transaction.effects.clone()),
            events: transaction.events.clone(),
            checkpoint_number: checkpoint.summary.sequence_number,
            timestamp: checkpoint.summary.timestamp_ms,
            balance_changes: derive_balance_changes_2(&transaction.effects, &checkpoint.object_set),
            unchanged_loaded_runtime_objects: transaction.unchanged_loaded_runtime_objects.clone(),
        }
    }

    pub(crate) fn canonical_transaction_object_keys(
        checkpoint: &Checkpoint,
        index: usize,
    ) -> Vec<ObjectKey> {
        let transaction = &checkpoint.transactions[index];
        get_transaction_object_set(
            &transaction.transaction,
            &transaction.effects,
            &transaction.unchanged_loaded_runtime_objects,
        )
        .into_iter()
        .collect()
    }

    pub(crate) fn response_object_keys(transaction: &ExecutedTransaction) -> Vec<ObjectKey> {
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
                ObjectKey(
                    object
                        .object_id
                        .as_deref()
                        .expect("object_id should be populated when requested")
                        .parse()
                        .expect("object_id should be valid"),
                    object
                        .version
                        .expect("version should be populated when requested")
                        .into(),
                )
            })
            .collect()
    }

    pub(crate) fn assert_identity_only_object_mask(transaction: &ExecutedTransaction) {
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

    pub(super) const LIST_PIPELINE_METRICS: [&str; 6] = [
        "kv_rpc_response_render_latency_ms",
        "kv_rpc_response_page_bytes",
        "kv_rpc_stream_first_frame_latency_ms",
        "kv_rpc_stream_frame_yield_wait_ms",
        "kv_rpc_stream_watermark_frames_total",
        "kv_rpc_final_stream_poll_wait_ms",
    ];

    pub(super) fn list_histogram<'a>(
        families: &'a [MetricFamily],
        name: &str,
        method: &str,
        resolution: &str,
    ) -> &'a Histogram {
        let family = families
            .iter()
            .find(|family| family.name() == name)
            .unwrap_or_else(|| panic!("metric family {name} not registered"));
        let [metric] = family.get_metric() else {
            panic!("{name} has unexpected series");
        };
        assert!(
            metric
                .get_label()
                .iter()
                .map(|label| (label.name(), label.value()))
                .eq([("method", method), ("resolution", resolution)]),
            "{name} has unexpected labels"
        );
        metric.get_histogram()
    }
    pub(super) fn list_counter<'a>(
        families: &'a [MetricFamily],
        name: &str,
        method: &str,
    ) -> &'a Counter {
        let family = families
            .iter()
            .find(|family| family.name() == name)
            .unwrap_or_else(|| panic!("metric family {name} not registered"));
        let [metric] = family.get_metric() else {
            panic!("{name} has unexpected series");
        };
        assert!(
            metric
                .get_label()
                .iter()
                .map(|label| (label.name(), label.value()))
                .eq([("method", method)]),
            "{name} has unexpected labels"
        );
        metric.get_counter()
    }

    pub(super) fn assert_list_metric_absent(families: &[MetricFamily], name: &str) {
        assert!(
            families.iter().all(|family| family.name() != name),
            "{name} unexpectedly registered"
        );
    }

    /// A kv-rpc server over the mock BigTable at `addr`, serving `alpha_features`, with every
    /// watermark it serves at checkpoint 10 and its service info loaded.
    pub(crate) async fn start_kv_rpc(
        addr: SocketAddr,
        stages: StagesConfig,
        alpha_features: AlphaFeatures,
    ) -> KvRpcServer {
        start_kv_rpc_at_heights(addr, stages, alpha_features, |_| 10).await
    }

    /// [`start_kv_rpc`], with the watermark of each pipeline it serves at `height(pipeline)`.
    pub(crate) async fn start_kv_rpc_at_heights(
        addr: SocketAddr,
        stages: StagesConfig,
        alpha_features: AlphaFeatures,
        height: impl Fn(&str) -> u64,
    ) -> KvRpcServer {
        let request_bigtable_concurrency = KvRpcConfig::default().request_bigtable_concurrency();
        start_kv_rpc_with(
            addr,
            stages,
            alpha_features,
            request_bigtable_concurrency,
            height,
        )
        .await
    }

    /// [`start_kv_rpc`], with each request limited to `request_bigtable_concurrency` BigTable
    /// reads at once.
    pub(crate) async fn start_kv_rpc_with_request_concurrency(
        addr: SocketAddr,
        stages: StagesConfig,
        alpha_features: AlphaFeatures,
        request_bigtable_concurrency: usize,
    ) -> KvRpcServer {
        start_kv_rpc_with(
            addr,
            stages,
            alpha_features,
            request_bigtable_concurrency,
            |_| 10,
        )
        .await
    }

    /// A kv-rpc server over the mock BigTable at `addr`, serving `alpha_features`, with each
    /// request limited to `request_bigtable_concurrency` BigTable reads at once, the watermark of
    /// each pipeline it serves at `height(pipeline)`, and its service info loaded.
    pub(crate) async fn start_kv_rpc_with(
        addr: SocketAddr,
        stages: StagesConfig,
        alpha_features: AlphaFeatures,
        request_bigtable_concurrency: usize,
        height: impl Fn(&str) -> u64,
    ) -> KvRpcServer {
        // Publish once. A watermark poller would race the handler for the
        // mock's next-read gate and fault injections.
        let config = KvRpcConfig::default();
        let kv_rpc = KvRpcServer::new_local_with_config(
            addr.to_string(),
            "test".to_string(),
            ChainIdentifier::default(),
            None,
            config.read_cache(),
            LedgerHistoryConfig::default(),
            request_bigtable_concurrency,
            config.monotonic_read_wait_timeout(),
            stages,
            WatermarkSource::IndexerStreams(vec![]),
            alpha_features,
        )
        .await
        .expect("start kv-rpc server");
        let watermarks = kv_rpc
            .served_pipelines
            .watermarks(|name| {
                let checkpoint = height(name);
                Some(CommitterWatermark {
                    checkpoint_hi_inclusive: checkpoint,
                    timestamp_ms_hi_inclusive: checkpoint * 1_000,
                    ..Default::default()
                })
            })
            .expect("every pipeline has a watermark");
        kv_rpc.publish_watermarks(watermarks);
        kv_rpc
    }

    pub(crate) fn mask(paths: &[&str]) -> prost_types::FieldMask {
        prost_types::FieldMask {
            paths: paths.iter().map(|path| path.to_string()).collect(),
        }
    }

    /// Write `id`'s history, `(checkpoint, version, status)` for each change in order, to the
    /// `objects` table (a live row or a tombstone), the `object_versions_by_checkpoint` index, and
    /// the `objects_v2` table, with the row's cells timestamped by its checkpoint.
    pub(crate) async fn insert_history(
        mock: &MockBigtableServer,
        id: ObjectID,
        history: &[(u64, u64, ObjectStatus)],
    ) {
        for &(checkpoint, version, status) in history {
            let version = SequenceNumber::from_u64(version);
            let cells = match status {
                ObjectStatus::Live => objects::encode(&Object::with_id_owner_version_for_testing(
                    id,
                    version,
                    Owner::AddressOwner(SuiAddress::ZERO),
                ))
                .unwrap()
                .to_vec(),
                // The status cell alone (`encode_tombstone`'s first cell): tests that want a
                // removing transaction add the `t` cell themselves.
                removed => objects::encode_tombstone(
                    removed,
                    &sui_types::digests::TransactionDigest::random(),
                )
                .unwrap()[..1]
                    .to_vec(),
            };
            mock.insert_row_at(
                sui_kvstore::tables::objects_v2::NAME,
                sui_kvstore::tables::objects_v2::encode_key(&ObjectKey(id, version)),
                cells.clone(),
                checkpoint_cell_timestamp_micros(checkpoint),
            )
            .await;
            mock.insert_row(
                objects::NAME,
                objects::encode_key(&ObjectKey(id, version)),
                cells,
            )
            .await;
            mock.insert_row(
                object_versions_by_checkpoint::NAME,
                object_versions_by_checkpoint::encode_key(&id, checkpoint),
                object_versions_by_checkpoint::encode(version, status),
            )
            .await;
        }
    }

    /// The timestamp, in microseconds, of the cells the `objects_v2` pipeline writes in
    /// `checkpoint`.
    pub(crate) fn checkpoint_cell_timestamp_micros(checkpoint: u64) -> i64 {
        sui_kvstore::tables::checkpoint_cell_timestamp_micros(checkpoint).unwrap()
    }

    pub(crate) fn ascending_options() -> QueryOptions {
        let mut options = QueryOptions::default();
        options.limit = Some(10);
        options.ordering = Some(Ordering::Ascending as i32);
        options
    }

    /// A sender predicate whose address does not parse, so no filter holding it compiles.
    fn unparseable_sender() -> SenderFilter {
        let mut sender = SenderFilter::default();
        sender.address = Some("0xnot-an-address".to_owned());
        sender
    }

    /// A transaction filter the server rejects with `InvalidArgument` (see [`unparseable_sender`]).
    pub(super) fn unparseable_transaction_filter() -> TransactionFilter {
        let mut literal = TransactionLiteral::default();
        literal.predicate = Some(transaction_literal::Predicate::Sender(unparseable_sender()));
        let mut term = TransactionTerm::default();
        term.literals = vec![literal];
        let mut filter = TransactionFilter::default();
        filter.terms = vec![term];
        filter
    }

    /// An event filter the server rejects with `InvalidArgument` (see [`unparseable_sender`]).
    pub(super) fn unparseable_event_filter() -> EventFilter {
        let mut literal = EventLiteral::default();
        literal.predicate = Some(event_literal::Predicate::Sender(unparseable_sender()));
        let mut term = EventTerm::default();
        term.literals = vec![literal];
        let mut filter = EventFilter::default();
        filter.terms = vec![term];
        filter
    }

    pub(super) async fn query_context(
        method: &'static str,
        checkpoint_hi_exclusive: u64,
    ) -> (QueryContext, tokio::task::JoinHandle<()>) {
        let (ctx, _registry, server) =
            query_context_with_registry(method, checkpoint_hi_exclusive).await;
        (ctx, server)
    }

    pub(super) async fn query_context_with_registry(
        method: &'static str,
        checkpoint_hi_exclusive: u64,
    ) -> (QueryContext, Registry, tokio::task::JoinHandle<()>) {
        let (ctx, registry, _mock, server) =
            query_context_with_mock_and_registry(method, checkpoint_hi_exclusive).await;
        (ctx, registry, server)
    }

    pub(crate) async fn query_context_with_mock_and_registry(
        method: &'static str,
        checkpoint_hi_exclusive: u64,
    ) -> (
        QueryContext,
        Registry,
        MockBigtableServer,
        tokio::task::JoinHandle<()>,
    ) {
        let mock = MockBigtableServer::new();
        let (addr, server) = mock.start().await.expect("start mock BigTable");
        let inner = InnerBigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .expect("connect to mock BigTable");

        let registry = Registry::new();
        let metrics = KvRpcMetrics::new(&registry);
        let client =
            BigTableClient::new(inner.clone(), 2, metrics.bigtable_limiter.clone(), method);
        let package_store: Arc<dyn PackageStore> =
            Arc::new(BigTablePackageStore::new(inner, false));
        let package_resolver = Arc::new(Resolver::new(package_store));

        let method_config = LedgerHistoryMethodConfig {
            timeout_ms: Some(5_000),
            default_limit_items: Some(10),
            max_limit_items: Some(100),
            render_ahead: Some(2),
        };
        let ledger_history = LedgerHistoryConfig {
            list_transactions: Some(method_config.clone()),
            list_events: Some(method_config.clone()),
            list_checkpoints: Some(method_config),
            list_object_versions: None,
            bitmap_bucket_budget_tx: Some(10),
            bitmap_bucket_budget_event: Some(10),
            bitmap_drain_probe_rows: None,
            watermark_beacon_buckets: None,
            max_bitmap_filter_literals: Some(1),
            bitmap_schema: Some(sui_kvstore::BitmapSchema::V2),
        };
        let stage = StageConfig {
            max_seeks_per_read: Some(2),
            concurrency: Some(1),
            ..Default::default()
        };
        // Stages whose seeks are buckets also cap their reads at 2 keys, so
        // every stage reads 2 keys at a time whichever buckets the test data
        // uses.
        let bucket_stage = StageConfig {
            max_keys_per_read: Some(2),
            ..stage.clone()
        };
        let stages = StagesConfig {
            tx_seq_digest: Some(bucket_stage.clone()),
            tx_cp_resolve: Some(bucket_stage),
            transactions: Some(stage.clone()),
            objects: Some(stage.clone()),
            checkpoints: Some(stage),
        };

        (
            QueryContext::new(
                client,
                package_resolver,
                metrics,
                method,
                checkpoint_hi_exclusive,
                ledger_history,
                stages,
            ),
            registry,
            mock,
            server,
        )
    }

    /// Write the `protocol_configs_v2` row the indexer writes for protocol version `version` of
    /// `Chain::Unknown`, rendered from the configs compiled into this binary.
    pub(crate) async fn insert_protocol_configs_v2_row(mock: &MockBigtableServer, version: u64) {
        let config = sui_protocol_config::ProtocolConfig::get_for_version(
            version.into(),
            sui_protocol_config::Chain::Unknown,
        );
        let attributes = config
            .render::<prost_types::Value>(&mut mysten_common::rpc_format::Unmetered)
            .expect("render protocol config");
        mock.insert_row(
            sui_kvstore::tables::protocol_configs_v2::NAME,
            sui_kvstore::tables::protocol_configs_v2::encode_key(version),
            sui_kvstore::tables::protocol_configs_v2::encode(attributes, config.feature_map()),
        )
        .await;
    }

    /// Write the `epochs` row of `epoch`, which runs protocol version `protocol_version`.
    pub(crate) async fn insert_epoch_protocol_version(
        mock: &MockBigtableServer,
        epoch: u64,
        protocol_version: u64,
    ) {
        use sui_kvstore::tables::epochs;
        mock.insert_row(
            epochs::NAME,
            epochs::encode_key(epoch),
            [
                (
                    epochs::col::EPOCH,
                    bytes::Bytes::copy_from_slice(&epoch.to_be_bytes()),
                ),
                (
                    epochs::col::PROTOCOL_VERSION,
                    bytes::Bytes::copy_from_slice(&protocol_version.to_be_bytes()),
                ),
            ],
        )
        .await;
    }

    /// A shared Move object of type `type_` at `version`, holding `contents`, whose leading UID
    /// is `id`.
    pub(crate) fn move_object(
        id: ObjectID,
        version: u64,
        type_: StructTag,
        contents: Vec<u8>,
    ) -> Object {
        assert!(contents.starts_with(id.as_ref()));
        // SAFETY: the contents are a BCS value of `type_`, which tests build from the Rust mirror
        // of the Move type, and the size limit only guards execution.
        let object = unsafe {
            MoveObject::new_from_execution_with_limit(
                type_.into(),
                false,
                SequenceNumber::from_u64(version),
                contents,
                u64::MAX,
            )
        }
        .expect("build the Move object");
        Object::new_move(
            object,
            Owner::Shared {
                initial_shared_version: SequenceNumber::from_u64(1),
            },
            TransactionDigest::genesis_marker(),
        )
    }

    /// The type `0x2::module::name`.
    pub(crate) fn framework_type(module: &str, name: &str) -> StructTag {
        StructTag {
            address: SUI_FRAMEWORK_ADDRESS,
            module: Identifier::new(module).unwrap(),
            name: Identifier::new(name).unwrap(),
            type_params: vec![],
        }
    }

    /// Write `object` to the mock's `objects` table.
    pub(crate) async fn insert_object(mock: &MockBigtableServer, object: &Object) {
        mock.insert_row(
            objects::NAME,
            objects::encode_key(&ObjectKey(object.id(), object.version())),
            objects::encode(object).unwrap(),
        )
        .await;
    }

    /// Write `address`'s `AddressAliases` object, listing `aliases`, the addresses that may sign
    /// for it.
    pub(crate) async fn insert_address_aliases(
        mock: &MockBigtableServer,
        address: SuiAddress,
        aliases: Vec<SuiAddress>,
    ) {
        let id = address_aliases_object_id(address).unwrap();
        let contents = bcs::to_bytes(&AddressAliases {
            id: UID::new(id),
            aliases: VecSet { contents: aliases },
        })
        .unwrap();
        insert_object(
            mock,
            &move_object(
                id,
                2,
                framework_type("address_alias", "AddressAliases"),
                contents,
            ),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use futures::TryStreamExt;
    use prometheus::core::Collector;
    use sui_kvstore::tables::protocol_configs_v2;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_kvstore::testing::insert_checkpoint_rows;
    use sui_protocol_config::ProtocolVersion;
    use sui_rpc::field::FieldMask;
    use sui_rpc::field::FieldMaskUtil;
    use sui_rpc::proto::sui::rpc::v2::QueryEndReason;
    use sui_types::digests::ChainIdentifier;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    use super::*;
    use crate::AlphaFeatures;
    use crate::KvRpcConfig;
    use crate::LedgerHistoryConfig;
    use crate::StagesConfig;
    use crate::WatermarkSource;
    use crate::bigtable_client::stage;
    use crate::v2::test_utils::insert_epoch_protocol_version;
    use crate::v2::test_utils::insert_protocol_configs_v2_row;
    use crate::v2::test_utils::start_kv_rpc;
    use sui_indexer_alt_framework_store_traits::CommitterWatermark;

    /// A replica over checkpoints 0 to 2 whose served height moves only when the test publishes
    /// one.
    struct Fixture {
        server: KvRpcServer,
        _mock: MockBigtableServer,
        _mock_server: tokio::task::JoinHandle<()>,
    }

    impl Fixture {
        async fn new() -> Self {
            let mock = MockBigtableServer::new();
            let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
            let mut builder = TestCheckpointBuilder::new(0);
            for object in 10..13 {
                builder = builder
                    .start_transaction(0)
                    .create_owned_object(object)
                    .finish_transaction();
                insert_checkpoint_rows(&mock, &builder.build_checkpoint()).await;
            }

            // A replica that follows indexer streams publishes only from `start_service`, which
            // this never calls, so `publish` alone moves the served height.
            let server = KvRpcServer::new_local_with_config(
                addr.to_string(),
                "test".to_string(),
                ChainIdentifier::default(),
                None,
                crate::ReadCacheConfig::default(),
                LedgerHistoryConfig::default(),
                KvRpcConfig::default().request_bigtable_concurrency(),
                KvRpcConfig::default().monotonic_read_wait_timeout(),
                StagesConfig::default(),
                WatermarkSource::IndexerStreams(vec![]),
                crate::AlphaFeatures::default(),
            )
            .await
            .expect("create kv-rpc server");

            Self {
                server,
                _mock: mock,
                _mock_server: mock_server,
            }
        }

        fn publish(&self, checkpoint: u64) {
            let watermarks = self
                .server
                .served_pipelines
                .watermarks(|_| {
                    Some(CommitterWatermark {
                        checkpoint_hi_inclusive: checkpoint,
                        timestamp_ms_hi_inclusive: checkpoint,
                        ..Default::default()
                    })
                })
                .expect("every pipeline has a watermark");
            self.server.publish_watermarks(watermarks);
        }

        /// `message` admitted at checkpoint 1, with checkpoint 2 published after admission.
        fn admitted_before_publish<T>(&self, message: T) -> tonic::Request<T> {
            self.publish(1);
            let request = self.server.admitted_request(message);
            self.publish(2);
            request
        }
    }

    #[tokio::test]
    async fn service_info_reports_the_admitted_height() {
        let fixture = Fixture::new().await;
        let request = fixture.admitted_before_publish(GetServiceInfoRequest::default());

        let info = fixture
            .server
            .get_service_info(request)
            .await
            .expect("service info")
            .into_inner();
        assert_eq!(info.checkpoint_height, Some(1));
    }

    #[tokio::test]
    async fn latest_checkpoint_is_the_admitted_height() {
        let fixture = Fixture::new().await;
        let mut message = GetCheckpointRequest::default();
        message.read_mask = Some(FieldMask::from_paths(["sequence_number"]));
        let request = fixture.admitted_before_publish(message);

        let checkpoint = fixture
            .server
            .get_checkpoint(request)
            .await
            .expect("latest checkpoint")
            .into_inner()
            .checkpoint
            .expect("response carries a checkpoint");
        assert_eq!(checkpoint.sequence_number, Some(1));
    }

    #[tokio::test]
    async fn checkpoint_list_stops_at_the_admitted_height() {
        let fixture = Fixture::new().await;
        let mut message = ListCheckpointsRequest::default();
        message.read_mask = Some(FieldMask::from_paths(["sequence_number"]));
        let request = fixture.admitted_before_publish(message);

        let frames: Vec<ListCheckpointsResponse> = fixture
            .server
            .list_checkpoints(request)
            .await
            .expect("list checkpoints")
            .into_inner()
            .try_collect()
            .await
            .expect("list checkpoints stream");

        let listed: Vec<u64> = frames
            .iter()
            .filter_map(|frame| frame.checkpoint.as_ref()?.sequence_number)
            .collect();
        assert_eq!(listed, [0, 1]);
        let terminal = frames.last().expect("terminal frame");
        assert_eq!(
            terminal.end.as_ref().map(|end| end.reason()),
            Some(QueryEndReason::LedgerTip)
        );
        assert_eq!(
            terminal.watermark.as_ref().and_then(|w| w.checkpoint),
            Some(1)
        );
    }

    /// A replica serving `protocol_configs_v2` over epoch 0, which runs [`ProtocolVersion::MIN`]
    /// and whose `protocol_configs_v2` row is present.
    async fn protocol_configs_v2_replica() -> (
        KvRpcServer,
        MockBigtableServer,
        tokio::task::JoinHandle<()>,
        u64,
    ) {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let version = ProtocolVersion::MIN.as_u64();
        insert_epoch_protocol_version(&mock, 0, version).await;
        insert_protocol_configs_v2_row(&mock, version).await;
        let server = start_kv_rpc(
            addr,
            StagesConfig::default(),
            AlphaFeatures {
                protocol_configs_v2: true,
                ..AlphaFeatures::default()
            },
        )
        .await;
        mock.clear_read_rows_calls().await;
        (server, mock, mock_server, version)
    }

    /// Every `(method, stage)` series of the server's request-limiter `reads_started` counter.
    fn limited_reads_started(server: &KvRpcServer) -> BTreeMap<(String, String), u64> {
        server
            .metrics
            .bigtable_limiter
            .reads_started
            .collect()
            .iter()
            .flat_map(|family| family.get_metric())
            .map(|metric| {
                let label = |name: &str| {
                    metric
                        .get_label()
                        .iter()
                        .find(|pair| pair.name() == name)
                        .unwrap_or_else(|| panic!("reads_started series without {name}"))
                        .value()
                        .to_owned()
                };
                (
                    (label("method"), label("stage")),
                    metric.get_counter().value() as u64,
                )
            })
            .collect()
    }

    /// The row keys of each `protocol_configs_v2` read the mock has seen.
    async fn protocol_configs_v2_reads(mock: &MockBigtableServer) -> Vec<Vec<bytes::Bytes>> {
        mock.read_rows_calls()
            .await
            .into_iter()
            .filter(|call| call.table == protocol_configs_v2::NAME)
            .map(|call| call.row_keys)
            .collect()
    }

    fn series(method: &str, stage: &str) -> (String, String) {
        (method.to_owned(), stage.to_owned())
    }

    /// `GetProtocolConfig` reads the served epoch's `epochs` row and the version's
    /// `protocol_configs_v2` row through the request's limited client, under its own method.
    #[tokio::test]
    async fn get_protocol_config_reads_through_the_request_limiter() {
        let (server, mock, mock_server, version) = protocol_configs_v2_replica().await;
        let mut message = GetProtocolConfigRequest::default();
        message.read_mask = Some(FieldMask::from_paths([
            "protocol_version",
            "feature_flags",
            "attributes",
            "configs",
        ]));

        let protocol_config =
            LedgerService::get_protocol_config(&server, server.admitted_request(message))
                .await
                .expect("protocol config")
                .into_inner()
                .protocol_config
                .expect("response carries a protocol config");
        assert_eq!(protocol_config.protocol_version, Some(version));
        assert!(!protocol_config.feature_flags.is_empty());

        assert_eq!(
            limited_reads_started(&server),
            BTreeMap::from([
                (series("GetProtocolConfig", stage::EPOCHS), 1),
                (series("GetProtocolConfig", stage::PROTOCOL_CONFIGS), 1),
            ])
        );
        let row_key = bytes::Bytes::from(protocol_configs_v2::encode_key(version));
        assert_eq!(protocol_configs_v2_reads(&mock).await, [vec![row_key]]);
        mock_server.abort();
    }

    /// `GetEpoch`'s `protocol_config`, served from the `protocol_configs_v2` table, reads the
    /// epoch's `epochs` row and the version's row through the request's limited client, under its
    /// own method.
    #[tokio::test]
    async fn get_epoch_protocol_config_reads_through_the_request_limiter() {
        let (server, mock, mock_server, version) = protocol_configs_v2_replica().await;
        let mut message = GetEpochRequest::default();
        message.read_mask = Some(FieldMask::from_paths(["protocol_config"]));

        let protocol_config = LedgerService::get_epoch(&server, server.admitted_request(message))
            .await
            .expect("epoch")
            .into_inner()
            .epoch
            .and_then(|epoch| epoch.protocol_config)
            .expect("response carries a protocol config");
        assert_eq!(protocol_config.protocol_version, Some(version));
        assert!(!protocol_config.feature_flags.is_empty());

        assert_eq!(
            limited_reads_started(&server),
            BTreeMap::from([
                (series("GetEpoch", stage::EPOCHS), 1),
                (series("GetEpoch", stage::PROTOCOL_CONFIGS), 1),
            ])
        );
        let row_key = bytes::Bytes::from(protocol_configs_v2::encode_key(version));
        assert_eq!(protocol_configs_v2_reads(&mock).await, [vec![row_key]]);
        mock_server.abort();
    }
}
