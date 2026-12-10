// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::Context as _;
use anyhow::anyhow;
use async_graphql::Context;
use async_graphql::Object;
use async_graphql::Result;
use async_graphql::connection::Connection;
use fastcrypto::encoding::Base58;
use fastcrypto::encoding::Encoding;
use futures::future::join_all;
use prost_types::FieldMask;
use sui_indexer_alt_reader::fullnode_client::Error::GrpcExecutionError;
use sui_indexer_alt_reader::fullnode_client::FullnodeClient;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::proto::sui::rpc::v2 as proto;
use sui_types::dynamic_field::DynamicFieldType;
use tonic::Code;

use crate::api::mutation::TransactionInputError;
use crate::api::scalars::base64::Base64;
use crate::api::scalars::digest::Digest;
use crate::api::scalars::domain::Domain;
use crate::api::scalars::id::Id;
use crate::api::scalars::json::Json;
use crate::api::scalars::sui_address::SuiAddress;
use crate::api::scalars::type_filter::TypeInput;
use crate::api::scalars::uint53::UInt53;
use crate::api::types::address;
use crate::api::types::address::Address;
use crate::api::types::address::AddressKey;
use crate::api::types::balance;
use crate::api::types::balance::Balance;
use crate::api::types::balance::BalanceKey;
use crate::api::types::checkpoint;
use crate::api::types::checkpoint::CCheckpoint;
use crate::api::types::checkpoint::Checkpoint;
use crate::api::types::checkpoint::filter::CheckpointFilter;
use crate::api::types::coin_metadata::CoinMetadata;
use crate::api::types::derived_object;
use crate::api::types::dynamic_field;
use crate::api::types::dynamic_field::DynamicField;
use crate::api::types::dynamic_field::NameKey;
use crate::api::types::epoch::CEpoch;
use crate::api::types::epoch::Epoch;
use crate::api::types::event::CEvent;
use crate::api::types::event::Event;
use crate::api::types::event::filter::EventFilter;
use crate::api::types::move_object::MoveObject;
use crate::api::types::move_package;
use crate::api::types::move_package::MovePackage;
use crate::api::types::move_package::PackageCheckpointFilter;
use crate::api::types::move_package::PackageKey;
use crate::api::types::move_type;
use crate::api::types::move_type::MoveType;
use crate::api::types::name_record::NameRecord;
use crate::api::types::node::Node;
use crate::api::types::object;
use crate::api::types::object::Object;
use crate::api::types::object::ObjectKey;
use crate::api::types::object::VersionFilter;
use crate::api::types::object_filter::ObjectFilter;
use crate::api::types::object_filter::ObjectFilterValidator as OFValidator;
use crate::api::types::protocol_configs::ProtocolConfigs;
use crate::api::types::service_config::ServiceConfig;
use crate::api::types::signature_verify;
use crate::api::types::signature_verify::IntentScope;
use crate::api::types::signature_verify::SignatureVerifyResult;
use crate::api::types::simulation_result::SimulationResult;
use crate::api::types::transaction::CTransaction;
use crate::api::types::transaction::Transaction;
use crate::api::types::transaction::filter::TransactionFilter;
use crate::api::types::transaction::filter::TransactionFilterValidator as TFValidator;
use crate::api::types::transaction_effects::TransactionEffects;
use crate::api::types::zklogin;
use crate::api::types::zklogin::ZkLoginIntentScope;
use crate::api::types::zklogin::ZkLoginVerifyResult;
use crate::error::RpcError;
use crate::error::bad_user_input;
use crate::error::feature_unavailable;
use crate::error::upcast;
use crate::pagination::Page;
use crate::pagination::PaginationConfig;
use crate::pagination::StreamConnection;
use crate::scope::Scope;
use crate::task::chain_identifier::ChainIdentifier;

#[derive(Default)]
pub struct Query {
    /// Queries will use this scope if it is populated, instead of creating a fresh scope from
    /// information in the request-wide [Context].
    pub(crate) scope: Option<Scope>,
}

#[Object]
impl Query {
    /// Fetch a `Node` by its globally unique `ID`. Returns `null` if the node cannot be found (e.g., the underlying data was pruned or never existed).
    async fn node(&self, ctx: &Context<'_>, id: Id) -> Option<Result<Node, RpcError>> {
        async {
            let scope = self.scope(ctx)?;
            Ok(match id {
                Id::Address(a) => Some(Node::Address(Box::new(Address::with_address(scope, a)))),

                Id::Checkpoint(s) => Checkpoint::with_sequence_number(scope, Some(s))
                    .map(Box::new)
                    .map(Node::Checkpoint),

                Id::DynamicFieldByAddress(a) => {
                    let object = Object::with_address(scope, a);
                    DynamicField::from_object(&object, ctx)
                        .await?
                        .map(Box::new)
                        .map(Node::DynamicField)
                }

                Id::DynamicFieldByRef(a, v, d) => {
                    let object = Object::with_ref(&scope, a, v, d);
                    DynamicField::from_object(&object, ctx)
                        .await?
                        .map(Box::new)
                        .map(Node::DynamicField)
                }

                Id::Epoch(e) => Some(Node::Epoch(Box::new(Epoch::with_id(scope, e)))),

                Id::MoveObjectByAddress(a) => {
                    let object = Object::with_address(scope, a);
                    MoveObject::from_object(&object, ctx)
                        .await?
                        .map(Box::new)
                        .map(Node::MoveObject)
                }

                Id::MoveObjectByRef(a, v, d) => {
                    let object = Object::with_ref(&scope, a, v, d);
                    MoveObject::from_object(&object, ctx)
                        .await?
                        .map(Box::new)
                        .map(Node::MoveObject)
                }

                Id::MovePackage(a) => Some(Node::MovePackage(Box::new(MovePackage::with_address(
                    scope, a,
                )))),

                Id::ObjectByAddress(a) => {
                    Some(Node::Object(Box::new(Object::with_address(scope, a))))
                }

                Id::ObjectByRef(a, v, d) => {
                    Some(Node::Object(Box::new(Object::with_ref(&scope, a, v, d))))
                }

                Id::Transaction(d) => Some(Node::Transaction(Box::new(Transaction::with_digest(
                    scope, d,
                )))),
            })
        }
        .await
        .transpose()
    }

    /// Look-up an account by its SuiAddress.
    ///
    /// If `rootVersion` is specified, nested dynamic field accesses will be fetched at or before this version. This can be used to fetch a child or descendant object bounded by its root object's version, when its immediate parent is wrapped, or a value in a dynamic object field. For any wrapped or child (object-owned) object, its root object can be defined recursively as:
    ///
    /// - The root object of the object it is wrapped in, if it is wrapped.
    /// - The root object of its owner, if it is owned by another object.
    /// - The object itself, if it is not object-owned or wrapped.
    ///
    /// Specifying a `rootVersion` disables nested queries for paginating owned objects or dynamic fields (these queries are only supported at checkpoint boundaries).
    ///
    /// If `atCheckpoint` is specified, the address will be fetched at the latest version as of this checkpoint. This will fail if the provided checkpoint is after the RPC's latest checkpoint.
    ///
    /// If none of the above are specified, the address is fetched at the checkpoint being viewed.
    ///
    /// If the address is fetched by name and the name does not resolve to an address (e.g. the name does not exist or has expired), `null` is returned.
    async fn address(
        &self,
        ctx: &Context<'_>,
        address: Option<SuiAddress>,
        name: Option<Domain>,
        root_version: Option<UInt53>,
        at_checkpoint: Option<UInt53>,
    ) -> Option<Result<Address, RpcError<address::Error>>> {
        async {
            Address::by_key(
                ctx,
                self.scope(ctx)?,
                AddressKey {
                    address,
                    name,
                    root_version,
                    at_checkpoint,
                },
            )
            .await
        }
        .await
        .transpose()
    }

    /// The network's genesis checkpoint digest (uniquely identifies the network), Base58-encoded.
    async fn chain_identifier(&self, ctx: &Context<'_>) -> Result<String, RpcError> {
        let chain_id: &ChainIdentifier = ctx.data()?;
        Ok(Base58::encode(chain_id.wait().await.as_bytes()))
    }

    /// Fetch a checkpoint by its sequence number or digest, or the latest checkpoint if neither is provided.
    ///
    /// It is an error to specify both `sequenceNumber` and `digest`.
    ///
    /// Returns `null` if the checkpoint does not exist in the store, either because it never existed or because it was pruned.
    async fn checkpoint(
        &self,
        ctx: &Context<'_>,
        sequence_number: Option<UInt53>,
        digest: Option<Digest>,
    ) -> Option<Result<Checkpoint, RpcError<checkpoint::Error>>> {
        async {
            let scope = self.scope(ctx)?;
            match (sequence_number, digest) {
                (Some(_), Some(_)) => Err(bad_user_input(checkpoint::Error::BothBoundsSet)),
                (None, Some(digest)) => Checkpoint::by_digest(ctx, scope, digest.into())
                    .await
                    .map_err(upcast),
                (sequence_number, None) => Ok(Checkpoint::with_sequence_number(
                    scope,
                    sequence_number.map(|s| s.into()),
                )),
            }
        }
        .await
        .transpose()
    }

    /// Paginate checkpoints in the network, optionally bounded to checkpoints in the given epoch.
    async fn checkpoints(
        &self,
        ctx: &Context<'_>,
        first: Option<u64>,
        after: Option<CCheckpoint>,
        last: Option<u64>,
        before: Option<CCheckpoint>,
        filter: Option<CheckpointFilter>,
    ) -> Option<Result<Connection<String, Checkpoint>, RpcError>> {
        Some(
            async {
                let scope = self.scope(ctx)?;
                let pagination: &PaginationConfig = ctx.data()?;
                let limits = pagination.limits("Query", "checkpoints");
                let page = Page::from_params(limits, first, after, last, before)?;

                let filter = filter.unwrap_or_default();
                Checkpoint::paginate(ctx, scope, page, filter).await
            }
            .await,
        )
    }

    /// Fetch the CoinMetadata for a given coin type.
    ///
    /// Returns `null` if no CoinMetadata object exists for the given coin type.
    async fn coin_metadata(
        &self,
        ctx: &Context<'_>,
        coin_type: TypeInput,
    ) -> Option<Result<CoinMetadata, RpcError<object::Error>>> {
        async { CoinMetadata::by_coin_type(ctx, self.scope(ctx)?, coin_type.into()).await }
            .await
            .transpose()
    }

    /// Fetch an epoch by its ID, or fetch the latest epoch if no ID is provided.
    ///
    /// Returns `null` if the epoch does not exist yet, or was pruned.
    async fn epoch(
        &self,
        ctx: &Context<'_>,
        epoch_id: Option<UInt53>,
    ) -> Option<Result<Epoch, RpcError>> {
        async {
            let scope = self.scope(ctx)?;
            Epoch::fetch(ctx, scope, epoch_id).await
        }
        .await
        .transpose()
    }

    /// Paginate epochs that are in the network.
    async fn epochs(
        &self,
        ctx: &Context<'_>,
        first: Option<u64>,
        after: Option<CEpoch>,
        last: Option<u64>,
        before: Option<CEpoch>,
    ) -> Option<Result<Connection<String, Epoch>, RpcError>> {
        async {
            let scope = self.scope(ctx)?;
            let pagination: &PaginationConfig = ctx.data()?;
            let limits = pagination.limits("Query", "epochs");
            let page = Page::from_params(limits, first, after, last, before)?;

            Epoch::paginate(ctx, &scope, page).await
        }
        .await
        .transpose()
    }

    /// Paginate events that are emitted in the network, optionally filtered by event filters.
    async fn events(
        &self,
        ctx: &Context<'_>,
        first: Option<u64>,
        after: Option<CEvent>,
        last: Option<u64>,
        before: Option<CEvent>,
        filter: Option<EventFilter>,
    ) -> Option<Result<StreamConnection<Event>, RpcError>> {
        Some(
            async {
                let scope = self.scope(ctx)?;
                let pagination: &PaginationConfig = ctx.data()?;
                let limits = pagination.limits("Query", "events");
                let page = Page::from_params(limits, first, after, last, before)?;

                Event::paginate(ctx, scope, page, filter.unwrap_or_default()).await
            }
            .await,
        )
    }

    /// Fetch addresses by their keys.
    ///
    /// Returns a list of addresses that is guaranteed to be the same length as `keys`. If an address in `keys` is fetched by name and the name does not resolve to an address, its corresponding entry in the result will be `null`.
    async fn multi_get_addresses(
        &self,
        ctx: &Context<'_>,
        keys: Vec<AddressKey>,
    ) -> Result<Vec<Option<Result<Address, RpcError<address::Error>>>>, RpcError> {
        let scope = self.scope(ctx)?;
        let addresses = keys.into_iter().map(|key| {
            let scope = scope.clone();
            async move { Address::by_key(ctx, scope, key).await.transpose() }
        });

        Ok(join_all(addresses).await)
    }

    /// Fetch balances by their addresses and coin types.
    ///
    /// Each result includes the total balance, the balance held in coin objects, and the balance held in the address's balance accumulator. Returns a list that is guaranteed to be the same length as `keys`. If an address has no balance of a given type, all three values are zero for that key.
    async fn multi_get_balances(
        &self,
        ctx: &Context<'_>,
        keys: Vec<BalanceKey>,
    ) -> Result<Vec<Balance>, RpcError<balance::Error>> {
        let scope = self.scope(ctx)?;
        let keys = keys
            .into_iter()
            .map(|key| (key.address.into(), key.coin_type.into()))
            .collect();

        // Query is only exposed at the request root or through Checkpoint.query, both of which
        // set a checkpoint bound.
        Ok(Balance::fetch_many(ctx, &scope, keys)
            .await?
            .context("Query scope is missing a checkpoint bound")?)
    }

    /// Fetch checkpoints by their sequence numbers.
    ///
    /// Returns a list of checkpoints that is guaranteed to be the same length as `keys`. If a checkpoint in `keys` could not be found in the store, its corresponding entry in the result will be `null`. This could be because the checkpoint does not exist yet, or because it was pruned.
    async fn multi_get_checkpoints(
        &self,
        ctx: &Context<'_>,
        keys: Vec<UInt53>,
    ) -> Result<Vec<Option<Checkpoint>>, RpcError> {
        let scope = self.scope(ctx)?;
        Ok(keys
            .into_iter()
            .map(|k| Checkpoint::with_sequence_number(scope.clone(), Some(k.into())))
            .collect())
    }

    /// Fetch epochs by their IDs.
    ///
    /// Returns a list of epochs that is guaranteed to be the same length as `keys`. If an epoch in `keys` could not be found in the store, its corresponding entry in the result will be `null`. This could be because the epoch does not exist yet, or because it was pruned.
    async fn multi_get_epochs(
        &self,
        ctx: &Context<'_>,
        keys: Vec<UInt53>,
    ) -> Result<Vec<Option<Result<Epoch, RpcError>>>, RpcError> {
        let scope = self.scope(ctx)?;
        let epochs = keys.into_iter().map(|key| {
            let scope = scope.clone();
            async move { Epoch::fetch(ctx, scope, Some(key)).await.transpose() }
        });

        Ok(join_all(epochs).await)
    }

    /// Access derived objects under parent objects using their names and optional version bounds.
    ///
    /// Each key can specify at most one of `version`, `rootVersion`, or `atCheckpoint`, with the same semantics as `Query.object`. Returns a list that is guaranteed to be the same length as `keys`. If a derived object has not been claimed, has been deleted, or is not available in the store, its corresponding entry is `null`.
    async fn multi_get_derived_objects(
        &self,
        ctx: &Context<'_>,
        keys: Vec<NameKey>,
    ) -> Result<Vec<Option<Result<MoveObject, RpcError<dynamic_field::Error>>>>, RpcError> {
        let scope = self.scope(ctx)?;
        // The outer Option lets GraphQL null an individual failed lookup instead of the list.
        let objects = keys.into_iter().map(|key| {
            let scope = scope.clone();
            async move { derived_object::by_key(ctx, scope, key).await.transpose() }
        });

        Ok(join_all(objects).await)
    }

    /// Access dynamic fields on parent objects using their names and optional version bounds.
    ///
    /// Each key can specify at most one of `version`, `rootVersion`, or `atCheckpoint`, with the same semantics as `Query.object`. Returns a list that is guaranteed to be the same length as `keys`. If a dynamic field could not be found, its corresponding entry in the result is `null`.
    async fn multi_get_dynamic_fields(
        &self,
        ctx: &Context<'_>,
        keys: Vec<NameKey>,
    ) -> Result<Vec<Option<Result<DynamicField, RpcError<dynamic_field::Error>>>>, RpcError> {
        let scope = self.scope(ctx)?;
        let fields = keys.into_iter().map(|key| {
            let scope = scope.clone();
            async move {
                DynamicField::by_key(ctx, scope, DynamicFieldType::DynamicField, key)
                    .await
                    .transpose()
            }
        });

        Ok(join_all(fields).await)
    }

    /// Access dynamic object fields on parent objects using their names and optional version bounds.
    ///
    /// Each key can specify at most one of `version`, `rootVersion`, or `atCheckpoint`, with the same semantics as `Query.object`. Returns a list that is guaranteed to be the same length as `keys`. If a dynamic object field could not be found, its corresponding entry in the result is `null`.
    async fn multi_get_dynamic_object_fields(
        &self,
        ctx: &Context<'_>,
        keys: Vec<NameKey>,
    ) -> Result<Vec<Option<Result<DynamicField, RpcError<dynamic_field::Error>>>>, RpcError> {
        let scope = self.scope(ctx)?;
        let fields = keys.into_iter().map(|key| {
            let scope = scope.clone();
            async move {
                DynamicField::by_key(ctx, scope, DynamicFieldType::DynamicObject, key)
                    .await
                    .transpose()
            }
        });

        Ok(join_all(fields).await)
    }

    /// Fetch objects by their keys.
    ///
    /// Returns a list of objects that is guaranteed to be the same length as `keys`. If an object in `keys` could not be found in the store, its corresponding entry in the result will be `null`. This could be because the object never existed, or because it was pruned.
    async fn multi_get_objects(
        &self,
        ctx: &Context<'_>,
        keys: Vec<ObjectKey>,
    ) -> Result<Vec<Option<Result<Object, RpcError<object::Error>>>>, RpcError> {
        let scope = self.scope(ctx)?;
        let objects = keys.into_iter().map(|key| {
            let scope = scope.clone();
            async move { Object::by_key(ctx, scope, key).await.transpose() }
        });

        Ok(join_all(objects).await)
    }

    /// Fetch packages by their keys.
    ///
    /// Returns a list of packages that is guaranteed to be the same length as `keys`. If a package in `keys` could not be found in the store, its corresponding entry in the result will be `null`. This could be because that address never pointed to a package, or because the package was pruned.
    async fn multi_get_packages(
        &self,
        ctx: &Context<'_>,
        keys: Vec<PackageKey>,
    ) -> Result<Vec<Option<Result<MovePackage, RpcError<move_package::Error>>>>, RpcError> {
        let scope = self.scope(ctx)?;
        let packages = keys.into_iter().map(|key| {
            let scope = scope.clone();
            async move { MovePackage::by_key(ctx, scope, key).await.transpose() }
        });

        Ok(join_all(packages).await)
    }

    /// Fetch transactions by their digests.
    ///
    /// Returns a list of transactions that is guaranteed to be the same length as `keys`. If a digest in `keys` could not be found in the store, its corresponding entry in the result will be `null`. This could be because the transaction never existed, or because it was pruned.
    async fn multi_get_transactions(
        &self,
        ctx: &Context<'_>,
        keys: Vec<Digest>,
    ) -> Result<Vec<Option<Result<Transaction, RpcError>>>, RpcError> {
        let scope = self.scope(ctx)?;
        let transactions = keys.into_iter().map(|digest| {
            let scope = scope.clone();
            async move { Transaction::fetch(ctx, scope, digest).await.transpose() }
        });

        Ok(join_all(transactions).await)
    }

    /// Fetch transaction effects by their transactions' digests.
    ///
    /// Returns a list of transaction effects that is guaranteed to be the same length as `keys`. If a digest in `keys` could not be found in the store, its corresponding entry in the result will be `null`. This could be because the transaction effects never existed, or because it was pruned.
    async fn multi_get_transaction_effects(
        &self,
        ctx: &Context<'_>,
        keys: Vec<Digest>,
    ) -> Result<Vec<Option<Result<TransactionEffects, RpcError>>>, RpcError> {
        let scope = self.scope(ctx)?;
        let effects = keys.into_iter().map(|digest| {
            let scope = scope.clone();
            async move {
                TransactionEffects::fetch(ctx, scope, digest)
                    .await
                    .transpose()
            }
        });

        Ok(join_all(effects).await)
    }

    /// Fetch types by their string representations.
    ///
    /// Types are canonicalized: In the input they can be at any package address at or after the package that first defines them, and in the output they will be relocated to the package that first defines them.
    ///
    /// Returns a list of types that is guaranteed to be the same length as `keys`. If a type in `keys` could not be found, its corresponding entry in the result will be `null`.
    async fn multi_get_types(
        &self,
        ctx: &Context<'_>,
        keys: Vec<TypeInput>,
    ) -> Result<Vec<Option<Result<MoveType, RpcError<move_type::Error>>>>, RpcError> {
        let scope = self.scope(ctx)?;
        let types = keys.into_iter().map(|type_| {
            let scope = scope.clone();
            async move {
                MoveType::canonicalize(type_.into(), scope)
                    .await
                    .transpose()
            }
        });

        Ok(join_all(types).await)
    }

    /// Look-up a Name Service NameRecord by its domain name.
    ///
    /// Returns `null` if the record does not exist or has expired.
    async fn name_record(
        &self,
        ctx: &Context<'_>,
        name: Domain,
    ) -> Option<Result<NameRecord, RpcError<object::Error>>> {
        async { NameRecord::by_domain(ctx, self.scope(ctx)?, name.into()).await }
            .await
            .transpose()
    }

    /// Fetch an object by its address.
    ///
    /// If `version` is specified, the object will be fetched at that exact version.
    ///
    /// If `rootVersion` is specified, the object will be fetched at the latest version at or before this version. Nested dynamic field accesses will also be subject to this bound. This can be used to fetch a child or ancestor object bounded by its root object's version. For any wrapped or child (object-owned) object, its root object can be defined recursively as:
    ///
    /// - The root object of the object it is wrapped in, if it is wrapped.
    /// - The root object of its owner, if it is owned by another object.
    /// - The object itself, if it is not object-owned or wrapped.
    ///
    /// Specifying a `version` or a `rootVersion` disables nested queries for paginating owned objects or dynamic fields (these queries are only supported at checkpoint boundaries).
    ///
    /// If `atCheckpoint` is specified, the object will be fetched at the latest version as of this checkpoint. This will fail if the provided checkpoint is after the RPC's latest checkpoint.
    ///
    /// If none of the above are specified, the object is fetched at the checkpoint being viewed.
    ///
    /// It is an error to specify more than one of `version`, `rootVersion`, or `atCheckpoint`.
    ///
    /// Returns `null` if an object cannot be found that meets this criteria.
    async fn object(
        &self,
        ctx: &Context<'_>,
        address: SuiAddress,
        version: Option<UInt53>,
        root_version: Option<UInt53>,
        at_checkpoint: Option<UInt53>,
    ) -> Option<Result<Object, RpcError<object::Error>>> {
        async {
            Object::by_key(
                ctx,
                self.scope(ctx)?,
                ObjectKey {
                    address,
                    version,
                    root_version,
                    at_checkpoint,
                },
            )
            .await
        }
        .await
        .transpose()
    }

    /// Paginate objects in the live object set, optionally filtered by owner and/or type. `filter` can be one of:
    ///
    /// - A filter on type (all live objects whose type matches that filter).
    /// - Fetching all objects owned by an address or object, optionally filtered by type.
    /// - Fetching all shared or immutable objects, filtered by type.
    async fn objects(
        &self,
        ctx: &Context<'_>,
        first: Option<u64>,
        after: Option<object::CLive>,
        last: Option<u64>,
        before: Option<object::CLive>,
        #[graphql(validator(custom = "OFValidator::default()"))] filter: ObjectFilter,
    ) -> Option<Result<Connection<String, Object>, RpcError<object::Error>>> {
        Some(
            async {
                let pagination: &PaginationConfig = ctx.data()?;
                let limits = pagination.limits("Query", "objects");
                let page = Page::from_params(limits, first, after, last, before)?;

                Object::paginate_live(ctx, self.scope(ctx)?, page, filter).await
            }
            .await,
        )
    }

    /// Paginate all versions of an object at `address`, optionally bounding the versions exclusively from below with `filter.afterVersion` or from above with `filter.beforeVersion`.
    async fn object_versions(
        &self,
        ctx: &Context<'_>,
        first: Option<u64>,
        after: Option<object::CVersion>,
        last: Option<u64>,
        before: Option<object::CVersion>,
        address: SuiAddress,
        filter: Option<VersionFilter>,
    ) -> Option<Result<Connection<String, Object>, RpcError>> {
        Some(
            async {
                let pagination: &PaginationConfig = ctx.data()?;
                let limits = pagination.limits("Query", "objectVersions");
                let page = Page::from_params(limits, first, after, last, before)?;

                Object::paginate_by_version(
                    ctx,
                    self.scope(ctx)?,
                    page,
                    address.into(),
                    filter.unwrap_or_default(),
                )
                .await
            }
            .await,
        )
    }

    /// Fetch a package by its address.
    ///
    /// If `version` is specified, the package loaded is the one that shares its original ID with the package at `address`, but whose version is `version`.
    ///
    /// If `atCheckpoint` is specified, the package loaded is the one with the largest version among all packages sharing an original ID with the package at `address` and was published at or before `atCheckpoint`.
    ///
    /// If neither are specified, the package is fetched at the checkpoint being viewed.
    ///
    /// It is an error to specify both `version` and `atCheckpoint`, and `null` will be returned if the package cannot be found as of the latest checkpoint, or the address points to an object that is not a package.
    ///
    /// Note that this interpretation of `version` and "latest" differs from the one used by `Query.object`, because non-system package upgrades generate objects with different IDs. To fetch a package using the versioning semantics of objects, use `Object.asMovePackage` nested under `Query.object`.
    async fn package(
        &self,
        ctx: &Context<'_>,
        address: SuiAddress,
        version: Option<UInt53>,
        at_checkpoint: Option<UInt53>,
    ) -> Option<Result<MovePackage, RpcError<move_package::Error>>> {
        async {
            MovePackage::by_key(
                ctx,
                self.scope(ctx)?,
                PackageKey {
                    address,
                    version,
                    at_checkpoint,
                },
            )
            .await
        }
        .await
        .transpose()
    }

    /// Paginate all packages published on-chain, optionally bounded to packages published strictly after `filter.afterCheckpoint` and/or strictly before `filter.beforeCheckpoint`.
    async fn packages(
        &self,
        ctx: &Context<'_>,
        first: Option<u64>,
        after: Option<move_package::CPackage>,
        last: Option<u64>,
        before: Option<move_package::CPackage>,
        filter: Option<PackageCheckpointFilter>,
    ) -> Option<Result<Connection<String, MovePackage>, RpcError>> {
        Some(
            async {
                let pagination: &PaginationConfig = ctx.data()?;
                let limits = pagination.limits("Query", "packages");
                let page = Page::from_params(limits, first, after, last, before)?;

                MovePackage::paginate_by_checkpoint(
                    ctx,
                    self.scope(ctx)?,
                    page,
                    filter.unwrap_or_default(),
                )
                .await
            }
            .await,
        )
    }

    /// Paginate all versions of a package at `address`, optionally bounding the versions exclusively from below with `filter.afterVersion` or from above with `filter.beforeVersion`.
    ///
    /// Different versions of a package will have different object IDs, unless they are system packages, but will share the same original ID.
    async fn package_versions(
        &self,
        ctx: &Context<'_>,
        first: Option<u64>,
        after: Option<object::CVersion>,
        last: Option<u64>,
        before: Option<object::CVersion>,
        address: SuiAddress,
        filter: Option<VersionFilter>,
    ) -> Option<Result<Connection<String, MovePackage>, RpcError>> {
        Some(
            async {
                let pagination: &PaginationConfig = ctx.data()?;
                let limits = pagination.limits("Query", "packageVersions");
                let page = Page::from_params(limits, first, after, last, before)?;

                MovePackage::paginate_by_version(
                    ctx,
                    self.scope(ctx)?,
                    page,
                    address.into(),
                    filter.unwrap_or_default(),
                )
                .await
            }
            .await,
        )
    }

    /// Fetch the protocol config by protocol version, or the latest protocol config used on chain if no version is provided.
    async fn protocol_configs(
        &self,
        ctx: &Context<'_>,
        version: Option<UInt53>,
    ) -> Option<Result<ProtocolConfigs, RpcError>> {
        async {
            if let Some(version) = version {
                Ok(Some(ProtocolConfigs::with_protocol_version(version.into())))
            } else {
                let scope = self.scope(ctx)?;
                ProtocolConfigs::latest(ctx, &scope).await
            }
        }
        .await
        .transpose()
    }

    /// Configuration for this RPC service.
    async fn service_config(&self, ctx: &Context<'_>) -> Result<ServiceConfig, RpcError> {
        let scope = self.scope(ctx)?;
        Ok(ServiceConfig { scope })
    }

    /// Fetch a transaction by its digest.
    ///
    /// Returns `null` if the transaction does not exist in the store, either because it never existed or because it was pruned.
    async fn transaction(
        &self,
        ctx: &Context<'_>,
        digest: Digest,
    ) -> Option<Result<Transaction, RpcError>> {
        async { Transaction::fetch(ctx, self.scope(ctx)?, digest).await }
            .await
            .transpose()
    }

    /// Fetch transaction effects by its transaction's digest.
    ///
    /// Returns `null` if the transaction effects do not exist in the store, either because that transaction was not executed, or it was pruned.
    async fn transaction_effects(
        &self,
        ctx: &Context<'_>,
        digest: Digest,
    ) -> Option<Result<TransactionEffects, RpcError>> {
        async { TransactionEffects::fetch(ctx, self.scope(ctx)?, digest).await }
            .await
            .transpose()
    }

    /// The transactions that exist in the network, optionally filtered by transaction filters.
    async fn transactions(
        &self,
        ctx: &Context<'_>,
        first: Option<u64>,
        after: Option<CTransaction>,
        last: Option<u64>,
        before: Option<CTransaction>,
        #[graphql(validator(custom = "TFValidator"))] filter: Option<TransactionFilter>,
    ) -> Option<Result<StreamConnection<Transaction>, RpcError>> {
        Some(
            async {
                let scope = self.scope(ctx)?;
                let pagination: &PaginationConfig = ctx.data()?;
                let limits = pagination.limits("Query", "transactions");
                let page = Page::from_params(limits, first, after, last, before)?;

                // Use the filter if provided, otherwise use default (unfiltered)
                let filter = filter.unwrap_or_default();
                Transaction::paginate(ctx, scope, page, filter).await
            }
            .await,
        )
    }

    /// Fetch a structured representation of a concrete type, including its layout information.
    ///
    /// Types are canonicalized: In the input they can be at any package address at or after the package that first defines them, and in the output they will be relocated to the package that first defines them.
    ///
    /// Fails if the type is malformed, returns `null` if a type mentioned does not exist.
    async fn type_(
        &self,
        ctx: &Context<'_>,
        type_: TypeInput,
    ) -> Option<Result<MoveType, RpcError<move_type::Error>>> {
        async { MoveType::canonicalize(type_.into(), self.scope(ctx)?).await }
            .await
            .transpose()
    }

    /// Simulate a transaction to preview its effects without executing it on chain.
    ///
    /// Accepts a JSON transaction matching the [Sui gRPC API schema](https://docs.sui.io/references/fullnode-protocol#sui-rpc-v2-Transaction).
    /// The JSON format allows for partial transaction specification where certain fields can be automatically resolved by the server.
    ///
    /// Alternatively, for already serialized transactions, you can pass BCS-encoded data:
    /// `{"bcs": {"value": "<base64>"}}`
    ///
    /// Unlike `executeTransaction`, this does not require signatures since the transaction is not committed to the blockchain. This allows for previewing transaction effects, estimating gas costs, and testing transaction logic without spending gas or requiring valid signatures.
    ///
    /// - `checksEnabled`: If true, enables transaction validation checks during simulation. Defaults to true.
    /// - `doGasSelection`: If true, enables automatic gas coin selection and budget estimation. Defaults to false.
    async fn simulate_transaction(
        &self,
        ctx: &Context<'_>,
        transaction: Json,
        checks_enabled: Option<bool>,
        do_gas_selection: Option<bool>,
    ) -> Result<SimulationResult, RpcError<TransactionInputError>> {
        let Some(fullnode_client) = ctx.data_opt::<FullnodeClient>() else {
            return Err(feature_unavailable("simulating transactions"));
        };

        // Convert Json to serde_json::Value and parse as proto::Transaction
        let json_value: serde_json::Value = transaction
            .try_into()
            .map_err(|err| bad_user_input(TransactionInputError::InvalidTransactionJson(err)))?;
        let proto_tx: proto::Transaction = serde_json::from_value(json_value)
            .map_err(|err| bad_user_input(TransactionInputError::InvalidTransactionJson(err)))?;

        let read_mask = FieldMask::from_paths([
            "transaction.effects",
            "transaction.transaction",
            "transaction.events.bcs",
            "transaction.balance_changes",
            "transaction.objects.objects.bcs",
            "transaction.transaction.bcs",
            "command_outputs",
        ]);

        // Simulate transaction via gRPC
        match fullnode_client
            .simulate_transaction(
                proto_tx,
                checks_enabled.unwrap_or(true),
                do_gas_selection.unwrap_or(false),
                read_mask,
            )
            .await
        {
            Ok(response) => {
                let scope = self.scope(ctx)?;
                let tx_data = response
                    .transaction
                    .as_ref()
                    .and_then(|executed_tx| executed_tx.transaction.as_ref())
                    .and_then(|tx| tx.bcs.as_ref())
                    .ok_or_else(|| anyhow!("Missing transaction or BCS in simulation response"))?
                    .deserialize()
                    .context("Failed to deserialize transaction from response")?;

                SimulationResult::from_simulation_response(scope, response, tx_data).map_err(upcast)
            }
            Err(GrpcExecutionError(status))
                if matches!(status.code(), Code::InvalidArgument | Code::NotFound) =>
            {
                Err(bad_user_input(TransactionInputError::InvalidArgument(
                    status.message().to_string(),
                )))
            }
            Err(other_error) => Err(anyhow!(other_error)
                .context("Failed to simulate transaction")
                .into()),
        }
    }

    /// Verify a signature is from the given `author`.
    ///
    /// Supports all signature types: Ed25519, Secp256k1, Secp256r1, MultiSig, ZkLogin, Passkey,
    /// ML-DSA-65, and Secp384r1.
    ///
    /// Returns successfully if the signature is valid. If the signature is invalid, returns an
    /// error with the reason for the failure.
    ///
    /// - `message` is either a serialized personal message or `TransactionData`, Base64-encoded.
    /// - `signature` is a serialized signature, also Base64-encoded.
    /// - `intentScope` indicates whether `message` is to be parsed as a personal message or
    ///   `TransactionData`.
    /// - `author` is the signer's address.
    /// - `checkAddressAliases`, if true, requires the signer to be one of `author`'s address aliases
    ///   as of the checkpoint being viewed (or `author` itself, if it has none configured). Defaults
    ///   to false.
    async fn verify_signature(
        &self,
        ctx: &Context<'_>,
        message: Base64,
        signature: Base64,
        intent_scope: IntentScope,
        author: SuiAddress,
        check_address_aliases: Option<bool>,
    ) -> Option<Result<SignatureVerifyResult, RpcError<signature_verify::Error>>> {
        Some(
            async {
                signature_verify::verify_signature(
                    ctx,
                    self.scope(ctx)?,
                    message,
                    signature,
                    intent_scope,
                    author,
                    check_address_aliases.unwrap_or(false),
                )
                .await
            }
            .await,
        )
    }

    /// Verify a zkLogin signature is from the given `author`.
    ///
    /// Returns successfully if the signature is valid. If the signature is invalid, returns an error with the reason for the failure.
    ///
    /// - `bytes` are either the bytes of a serialized personal message, or `TransactionData`, Base64-encoded.
    /// - `signature` is a serialized zkLogin signature, also Base64-encoded.
    /// - `intentScope` indicates whether `bytes` are to be parsed as a personal message or `TransactionData`.
    /// - `author` is the signer's address.
    #[graphql(deprecation = "Use `verifySignature` instead, which supports all signature types.")]
    async fn verify_zk_login_signature(
        &self,
        ctx: &Context<'_>,
        bytes: Base64,
        signature: Base64,
        intent_scope: ZkLoginIntentScope,
        author: SuiAddress,
    ) -> Option<Result<ZkLoginVerifyResult, RpcError<zklogin::Error>>> {
        Some(
            async {
                zklogin::verify_signature(
                    ctx,
                    self.scope(ctx)?,
                    bytes,
                    signature,
                    intent_scope,
                    author,
                )
                .await
            }
            .await,
        )
    }
}

impl Query {
    /// The scope under which all queries are supposed to be queried.
    fn scope<E: std::error::Error>(&self, ctx: &Context<'_>) -> Result<Scope, RpcError<E>> {
        self.scope.clone().map_or_else(|| Scope::new(ctx), Ok)
    }
}
