// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use futures::StreamExt;
use futures::TryStreamExt;
use futures::future;
use futures::stream;
use futures::stream::BoxStream;
use futures::stream::FuturesUnordered;
use std::collections::HashMap;
use std::sync::Arc;
use sui_kvstore::ObjectStatus;
use sui_kvstore::tables::objects::ObjectTombstone;
use sui_kvstore::tables::objects::ObjectVersionRow;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::proto::sui::rpc::v2::BatchGetObjectsRequest;
use sui_rpc::proto::sui::rpc::v2::BatchGetObjectsResponse;
use sui_rpc::proto::sui::rpc::v2::Object as ProtoObject;
use sui_rpc::proto::sui::rpc::v2::{GetObjectRequest, GetObjectResponse, GetObjectResult};
use sui_rpc_api::AtCheckpointUpperBound;
use sui_rpc_api::NotServedHereCause;
use sui_rpc_api::ObjectNotFoundError;
use sui_rpc_api::ObjectRemoval;
use sui_rpc_api::RpcError;
use sui_rpc_api::grpc::v2::ledger_service::{ObjectSelector, validate_get_object_requests};
use sui_rpc_api::ledger_history::object_versions::ObjectRemovalKind;
use sui_rpc_api::not_served_here;
use sui_types::base_types::{ObjectID, SequenceNumber};
use sui_types::object::Object;
use sui_types::storage::ObjectKey;

use crate::KvRpcServer;
use crate::PackageResolver;
use crate::bigtable_client::BigTableClient;
use crate::config::{DEFAULT_RENDER_AHEAD, PipelineStage};
use crate::pipeline::{
    KeyedBatchOutput, MarkedKeyedUpstream, MissingRow, RenderAheadError, ResolvedWatermarked,
    SeekUnit, Watermarked, pipelined_chunks, pipelined_keyed_batches, render_ahead,
};
use crate::render::needs_only_object_id_and_version;
use crate::render::object_to_response;
use crate::render::object_version_to_response;
use crate::request_cache::{CacheFetcher, CachedValue, RequestCache};
use crate::served_height::ServedHeight;

pub const MAX_BATCH_REQUESTS: usize = 1000;

/// Serve `GetObject`. Without `objects_v2`, only latest and exact-version reads are served, from
/// the `objects` table, whatever checkpoint wrote them. With it, every row comes from
/// `objects_v2`, and every read is bounded by the served height and planned as [`BoundedReads`]
/// says, so a version written above the served height never answers it. A read that resolves to
/// a deletion or wrap answers `NOT_FOUND`, with an `OBJECT_REMOVED` detail with `objects_v2` (see
/// [`respond`]). Every BigTable read goes through the request's limiter.
pub(crate) async fn get_object(
    server: &KvRpcServer,
    request: tonic::Request<GetObjectRequest>,
) -> Result<GetObjectResponse, RpcError> {
    let served_height = ServedHeight::of(&request);
    let mut request = request.into_inner();
    let read_mask = request.read_mask.take();
    let (requests, read_mask) =
        validate_get_object_requests(std::slice::from_ref(&request), read_mask, false)?;
    let (address, selector) = requests[0];
    let object_id: ObjectID = address.into();
    let client = server.limited_client("GetObject", served_height.as_ref().ok().copied());
    // Both checks fail the request whatever the object's state, so they come before the reads.
    let bounded_reads = server.bounded_reads(client.clone(), served_height, [selector])?;
    let objects = ObjectReads {
        client,
        version_only: needs_only_object_id_and_version(&read_mask),
        objects_v2: server.alpha_features.objects_v2,
    };
    let answer = match plan_lookup(object_id, selector, bounded_reads.as_ref()) {
        LookupPlan::Resolved(answer) => answer,
        LookupPlan::NeedsScan(scan) => scan.run(&objects).await?,
    };
    let rows = match answer.row_key() {
        Some(key) => objects.rows(vec![key]).await?,
        None => HashMap::new(),
    };
    let found = answer.complete(&rows)?;
    let message = respond(
        found.as_ref(),
        object_id,
        selector.not_found(address),
        server.alpha_features.objects_v2,
        &read_mask,
        &server.package_resolver,
    )
    .await?;
    Ok(GetObjectResponse::new(message))
}

/// Serve a batch as its distinct lookups, read and rendered as they become ready:
///
/// 1. Each lookup first learns which object row answers it, if any. Without `objects_v2`, an
///    exact version names its row, and a latest lookup reads its object with one reverse scan of
///    `objects`. With `objects_v2`, every lookup is bounded by the served height and planned as
///    [`BoundedReads`] says: a `version` lookup names its row, which counts only if it was
///    written by its `at_checkpoint`, or by the served height. A latest or `max_version` lookup
///    scans `objects_v2`. With a progress-aware cache, latest scans leave live object contents
///    to the keyed reads so they can be reused across heights. An `at_checkpoint` lookup alone
///    reads `object_versions_by_checkpoint` (see [`AtCheckpointReads`]) for the row that answers it.
///    The scans run in groups of at most the `objects` stage's `max-seeks-per-read`, each group
///    one read of a [`pipelined_chunks`] stage, at most the stage's `concurrency` groups at a
///    time. Groups are taken in order; within the group being taken, each lookup's answer moves
///    on as its own scan ends, without waiting for the rest of its group.
/// 2. The rows the lookups name are read from `objects`, or `objects_v2` with `objects_v2`, as the
///    lookups arrive, by [`pipelined_keyed_batches`] under the `objects` stage
///    ([`crate::config::StagesConfig::objects`]): reads of at most `max-seeks-per-read` keys, at
///    most `concurrency` of them at a time, and each row at most once per request. A lookup whose
///    row is missing is `NOT_FOUND`, unless a scan already found that version. A missing row or
///    a status that disagrees with the scan then means `INTERNAL`. A tombstone is otherwise
///    `NOT_FOUND`, with an `OBJECT_REMOVED` detail with `objects_v2` (see [`respond`]).
/// 3. Each lookup is rendered once, at most `DEFAULT_RENDER_AHEAD` at a time (the list endpoints'
///    default render-ahead), and every request for it gets the result.
///
/// Every BigTable read of the batch, scans and row reads alike, shares one request-scoped
/// limiter, and each `(object_id, checkpoint)` of the version index is read at most once per
/// request. Rendering is not limited by it: package loads go through the server-wide
/// [`PackageResolver`]. A lookup whose `at_checkpoint` is above the served height fails without
/// a read, and a batch with a lookup that the instance cannot serve fails as a whole.
///
/// When the read mask asks for nothing but `object_id`, `version` and `display`, which kv-rpc
/// does not render, a lookup that the version index resolves to a live version is answered by
/// its scans alone, and the row reads fetch only row keys and tombstones, not object
/// contents.
pub(crate) async fn batch_get_objects(
    server: &KvRpcServer,
    request: tonic::Request<BatchGetObjectsRequest>,
) -> Result<BatchGetObjectsResponse, RpcError> {
    let served_height = ServedHeight::of(&request);
    let BatchGetObjectsRequest {
        requests,
        read_mask,
        ..
    } = request.into_inner();
    if requests.len() > MAX_BATCH_REQUESTS {
        return Err(RpcError::new(
            tonic::Code::InvalidArgument,
            format!("number of batch requests exceed limit of {MAX_BATCH_REQUESTS}"),
        ));
    }
    let (requests, read_mask) = validate_get_object_requests(&requests, read_mask, true)?;
    let version_only = needs_only_object_id_and_version(&read_mask);

    // Requests for the same object state share one lookup: `request_lookups[i]` is the index in
    // `lookups` of request `i`'s lookup.
    let mut lookups = Vec::new();
    let mut lookup_indexes = HashMap::new();
    let request_lookups: Vec<usize> = requests
        .into_iter()
        .map(|lookup| {
            *lookup_indexes.entry(lookup).or_insert_with(|| {
                lookups.push(lookup);
                lookups.len() - 1
            })
        })
        .collect();
    let lookup_count = lookups.len();

    // Every read of the batch goes through this client, under one request-wide limiter.
    let limited_client =
        server.limited_client("BatchGetObjects", served_height.as_ref().ok().copied());
    let bounded_reads = server.bounded_reads(
        limited_client.clone(),
        served_height,
        lookups.iter().map(|&(_, selector)| selector),
    )?;
    let objects = ObjectReads {
        client: limited_client,
        version_only,
        objects_v2: server.alpha_features.objects_v2,
    };

    let mut resolved_without_scan = Vec::new();
    let mut scans = Vec::new();
    for (index, &(address, selector)) in lookups.iter().enumerate() {
        match plan_lookup(address.into(), selector, bounded_reads.as_ref()) {
            LookupPlan::Resolved(answer) => resolved_without_scan.push((index, answer)),
            LookupPlan::NeedsScan(scan) => scans.push((index, scan)),
        }
    }

    // Scans run in groups of at most the `objects` stage's `max-seeks-per-read`, at most its
    // `concurrency` groups at a time. A group's drainer task runs its scans at once and each to
    // its end, so a scan returns its permit whether or not the `objects` reads below are taking
    // lookups. Groups are taken in order, and within the group being taken each lookup's answer
    // moves on as its own scan ends. Answers carry their lookup's index, so the order they end
    // in does not matter.
    let objects_stage = server.stages.stage(PipelineStage::Objects);
    let scans: BoxStream<'static, Result<Watermarked<(usize, Scan)>, RpcError>> =
        stream::iter(scans.into_iter().map(|scan| Ok(Watermarked::Item(scan)))).boxed();
    let scanned = pipelined_chunks(
        scans,
        objects_stage.max_seeks_per_read,
        objects_stage.concurrency,
        None,
        SeekUnit::Item,
        {
            let objects = objects.clone();
            move |group: Vec<(usize, Scan)>| {
                let answers: FuturesUnordered<_> = group
                    .into_iter()
                    .map(|(index, scan)| {
                        let objects = objects.clone();
                        async move { Ok::<_, RpcError>((index, scan.run(&objects).await?)) }
                    })
                    .collect();
                future::ready(Ok::<_, RpcError>(answers.boxed()))
            }
        },
    );
    // Exact versions go out in key order, so an `objects` read covers one run of adjacent keys.
    resolved_without_scan.sort_by_key(|(_, answer)| answer.row_key());
    let resolved_without_scan = stream::iter(
        resolved_without_scan
            .into_iter()
            .map(|answer| Ok(Watermarked::Item(answer))),
    )
    .boxed();
    let lookups_with_keys: MarkedKeyedUpstream<(usize, ObjectsStageInput), ObjectKey, RpcError> =
        stream::select(resolved_without_scan, scanned)
            .map_ok(|frame| {
                frame.map_item(|(index, answer)| {
                    let keys = answer.row_keys();
                    ((index, answer), keys)
                })
            })
            .boxed();

    let fetcher: Arc<dyn CacheFetcher<ObjectKey, FoundRow>> = Arc::new(objects);
    let answered: BoxStream<'static, Result<ResolvedWatermarked<LookupWithRows>, RpcError>> =
        pipelined_keyed_batches(
            lookups_with_keys,
            objects_stage.max_seeks_per_read,
            objects_stage.concurrency,
            objects_stage.min_seeks_per_split_read,
            fetcher,
            MissingRow::Omit,
        )
        // The lookups carry no watermarks.
        .try_filter_map(|frame| {
            future::ready(Ok(match frame {
                Watermarked::Item(item) => Some(ResolvedWatermarked::Item(item)),
                Watermarked::Watermark(_) => None,
            }))
        })
        .boxed();

    let mut rendered = render_ahead(answered, DEFAULT_RENDER_AHEAD, {
        let read_mask = Arc::new(read_mask);
        let resolver = server.package_resolver.clone();
        let removal_details = server.alpha_features.objects_v2;
        move |((index, answer), rows)| {
            let (address, selector) = lookups[index];
            let read_mask = read_mask.clone();
            let resolver = resolver.clone();
            async move {
                // The lookup's own answer, error or not, goes to its requests.
                let result = match answer.complete(&rows) {
                    Ok(found) => respond(
                        found.as_ref(),
                        address.into(),
                        selector.not_found(address),
                        removal_details,
                        &read_mask,
                        &resolver,
                    )
                    .await
                    .map(GetObjectResult::new_object),
                    Err(err) => Err(err),
                };
                let result = result
                    .unwrap_or_else(|err| GetObjectResult::new_error(err.into_status_proto()));
                Ok::<_, RpcError>((index, result))
            }
        }
    });

    let mut results: Vec<Option<GetObjectResult>> = vec![None; lookup_count];
    while let Some(frame) = rendered.next().await {
        match frame {
            Ok(ResolvedWatermarked::Item((index, result))) => results[index] = Some(result),
            Ok(ResolvedWatermarked::Watermark { .. }) => {}
            Err(RenderAheadError::Upstream(err) | RenderAheadError::Render(err)) => {
                return Err(err);
            }
        }
    }

    // A lookup's result goes to every request for it; the last of those requests takes it.
    let mut requests_left = vec![0usize; lookup_count];
    for &lookup in &request_lookups {
        requests_left[lookup] += 1;
    }
    let objects = request_lookups
        .into_iter()
        .map(|lookup| {
            requests_left[lookup] -= 1;
            let result = if requests_left[lookup] == 0 {
                results[lookup].take()
            } else {
                results[lookup].clone()
            };
            result.ok_or_else(|| {
                RpcError::new(
                    tonic::Code::Internal,
                    "BatchGetObjects: a lookup ended without a result",
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(BatchGetObjectsResponse::new(objects))
}

/// The bounds of a `max_version` read: it selects the object's newest version at or below
/// `max_version` written by the end of checkpoint `height`, and finds nothing if that version was
/// written after `checkpoint`.
#[derive(Clone, Copy, Debug)]
struct Bounds {
    max_version: u64,
    checkpoint: u64,
    height: u64,
}

/// A version found by the version index or a stripped scan must have a matching object row.
/// A missing row or a different version or status means the reads disagree, which is `INTERNAL`.
fn check_known_version(
    key: ObjectKey,
    status: ObjectStatus,
    row: Option<&Found>,
) -> Result<Found, RpcError> {
    let agrees = |found: &Found| match found {
        Found::Object(_) | Found::Version(_) => status == ObjectStatus::Live,
        Found::Removed(removal) => {
            status != ObjectStatus::Live && removal.kind == removal_kind(status)
        }
    };
    match row {
        Some(found) if found.version() == key.1 && agrees(found) => Ok(found.clone()),
        _ => Err(RpcError::new(
            tonic::Code::Internal,
            format!("scan found {key:?} as {status:?}, but objects_v2 has no matching row"),
        )),
    }
}

/// The kind of removal a tombstone or version index row with `status` records.
pub(super) fn removal_kind(status: ObjectStatus) -> ObjectRemovalKind {
    match status {
        ObjectStatus::Deleted => ObjectRemovalKind::Deleted,
        ObjectStatus::Wrapped => ObjectRemovalKind::Wrapped,
        ObjectStatus::Live => unreachable!("removals are deleted or wrapped"),
    }
}

/// An object as a read found it: the whole object, or, for a read mask that needs only
/// `object_id` and `version`, just its version; or the removal a tombstone row records.
#[derive(Clone)]
enum Found {
    Object(Arc<Object>),
    Version(SequenceNumber),
    Removed(ObjectRemoval),
}

impl Found {
    /// The `objects` row at `version`.
    fn from_row(version: SequenceNumber, row: ObjectVersionRow) -> Self {
        match row {
            ObjectVersionRow::Live(Some(object)) => Found::Object(Arc::new(object)),
            ObjectVersionRow::Live(None) => Found::Version(version),
            ObjectVersionRow::Tombstone(ObjectTombstone { status, .. }) => {
                Found::Removed(ObjectRemoval {
                    version: version.value(),
                    kind: removal_kind(status),
                })
            }
        }
    }

    fn version(&self) -> SequenceNumber {
        match self {
            Found::Object(object) => object.version(),
            Found::Version(version) => *version,
            Found::Removed(removal) => SequenceNumber::from_u64(removal.version),
        }
    }
}

/// An object row as a read found it, with the checkpoint that wrote it, which only `objects_v2`
/// rows record.
#[derive(Clone)]
struct FoundRow {
    found: Found,
    written_at: Option<u64>,
}

/// The answer to a read of `object_id` that found `found`: the live version rendered with
/// `read_mask`, or `not_found`. With `removal_details`, set with `objects_v2`, which records
/// every removal, a read that resolved to a deletion or wrap adds an `OBJECT_REMOVED` detail.
/// Without it, the `objects` table may lack tombstones, so no read describes a removal.
async fn respond(
    found: Option<&Found>,
    object_id: ObjectID,
    not_found: ObjectNotFoundError,
    removal_details: bool,
    read_mask: &FieldMaskTree,
    resolver: &PackageResolver,
) -> Result<ProtoObject, RpcError> {
    match found {
        Some(Found::Object(object)) => Ok(object_to_response(object, read_mask, resolver).await),
        Some(Found::Version(version)) => Ok(object_version_to_response(object_id, *version)),
        Some(Found::Removed(_)) if !removal_details => Err(not_found.into()),
        Some(Found::Removed(removal)) => Err(not_found.removed(*removal).into()),
        None => Err(not_found.into()),
    }
}

/// A batch lookup after its row reads: its index in the batch's lookups, its
/// [`ObjectsStageInput`], and the rows of the keys it listed.
type LookupWithRows = KeyedBatchOutput<(usize, ObjectsStageInput), ObjectKey, FoundRow>;

/// How a lookup is answered before any row multi-get: resolved up to one object row (or already
/// failed), or only after a scan.
enum LookupPlan {
    Resolved(ObjectsStageInput),
    NeedsScan(Scan),
}

/// Plans the lookup of `object_id` by `selector`. A lookup that fails without a read, like one
/// whose `at_checkpoint` is above the served height, resolves to its failure, so in a batch it
/// fails alone.
fn plan_lookup(
    object_id: ObjectID,
    selector: ObjectSelector,
    bounded_reads: Option<&BoundedReads>,
) -> LookupPlan {
    plan_selector(object_id, selector, bounded_reads)
        .unwrap_or_else(|err| LookupPlan::Resolved(ObjectsStageInput::Failed(err)))
}

/// [`plan_lookup`]'s plan, or the error the lookup fails with. With `bounded_reads`, which
/// `objects_v2` instances have for every request, a lookup reads as it says: a latest read is
/// planned as a `max_version` read with no bound on the version, and an exact-version read as
/// that version with `at_checkpoint` at the served height. The caller's `NOT_FOUND` names the
/// request's own selector.
///
/// A `version` bounded by `at_checkpoint` names its row at once. A `max_version` read counts
/// versions up to the served height, and its `at_checkpoint` defaults to it. An `at_checkpoint`
/// read alone finds its version in the version index.
fn plan_selector(
    object_id: ObjectID,
    selector: ObjectSelector,
    bounded_reads: Option<&BoundedReads>,
) -> Result<LookupPlan, RpcError> {
    let latest = matches!(selector, ObjectSelector::Latest);
    let selector = match (selector, bounded_reads) {
        (ObjectSelector::Latest, Some(_)) => ObjectSelector::MaxVersion {
            max_version: u64::MAX,
            at_checkpoint: None,
        },
        (
            ObjectSelector::Version {
                version,
                at_checkpoint: None,
            },
            Some(reads),
        ) => ObjectSelector::Version {
            version,
            at_checkpoint: Some(reads.served_height.checkpoint),
        },
        (selector, _) => selector,
    };
    // The reads of a lookup that picks its version by a bound, if its `at_checkpoint` is at or
    // below the served height.
    let bounded = |at_checkpoint: Option<u64>| {
        let reads = bounded_reads.ok_or_else(|| {
            RpcError::new(
                tonic::Code::Internal,
                "a read that picks its version by a bound has no bounded reads",
            )
        })?;
        if let Some(checkpoint) = at_checkpoint {
            AtCheckpointUpperBound::new(reads.served_height.checkpoint).check(checkpoint)?;
        }
        Ok::<_, RpcError>(reads)
    };
    Ok(match selector {
        ObjectSelector::Latest => LookupPlan::NeedsScan(Scan::Latest(object_id)),
        ObjectSelector::Version {
            version,
            at_checkpoint: None,
        } => LookupPlan::Resolved(ObjectsStageInput::RequestedRow(ObjectKey(
            object_id,
            version.into(),
        ))),
        ObjectSelector::Version {
            version,
            at_checkpoint: Some(checkpoint),
        } => {
            bounded(Some(checkpoint))?;
            LookupPlan::Resolved(ObjectsStageInput::WrittenByCheckpoint {
                key: ObjectKey(object_id, version.into()),
                checkpoint,
            })
        }
        ObjectSelector::MaxVersion {
            max_version,
            at_checkpoint,
        } => {
            let reads = bounded(at_checkpoint)?;
            let served_checkpoint = reads.served_height.checkpoint;
            LookupPlan::NeedsScan(Scan::NewestWrittenBy {
                object_id,
                split_contents: latest && reads.split_latest,
                bounds: Bounds {
                    max_version,
                    checkpoint: at_checkpoint.unwrap_or(served_checkpoint),
                    height: served_checkpoint,
                },
            })
        }
        ObjectSelector::AtCheckpoint(checkpoint) => LookupPlan::NeedsScan(Scan::AtCheckpoint {
            reads: bounded(Some(checkpoint))?.version_index()?.clone(),
            object_id,
            checkpoint,
        }),
    })
}

/// A scan that a lookup starts with, before any row multi-get.
enum Scan {
    /// The newest version of the object, from one reverse scan of `objects`. Only an instance
    /// without `objects_v2` reads it: with it, a latest read is bounded by the served height.
    Latest(ObjectID),
    /// An `at_checkpoint` read alone: the object's version at the end of `checkpoint`, from the
    /// version index, names the `objects_v2` row that answers it (see [`check_known_version`]).
    AtCheckpoint {
        reads: Arc<AtCheckpointReads>,
        object_id: ObjectID,
        checkpoint: u64,
    },
    /// A latest or `max_version` scan selects the newest row at or below `bounds.max_version`
    /// written by `bounds.height`. It answers only if written by `bounds.checkpoint`.
    NewestWrittenBy {
        object_id: ObjectID,
        bounds: Bounds,
        split_contents: bool,
    },
}

impl Scan {
    async fn run(self, objects: &ObjectReads) -> Result<ObjectsStageInput, RpcError> {
        Ok(match self {
            Scan::Latest(object_id) => ObjectsStageInput::Scanned(objects.latest(object_id).await?),
            Scan::NewestWrittenBy {
                object_id,
                bounds,
                split_contents,
            } => {
                let found = objects
                    .client
                    .get_newest_object_v2(
                        object_id,
                        bounds.max_version.into(),
                        Some(bounds.height),
                        !objects.version_only && !split_contents,
                    )
                    .await?
                    .filter(|(_, row)| row.checkpoint <= bounds.checkpoint)
                    .map(|(version, row)| Found::from_row(version, row.row));
                match found {
                    Some(Found::Version(version)) if !objects.version_only => {
                        ObjectsStageInput::KnownVersion {
                            key: ObjectKey(object_id, version),
                            status: ObjectStatus::Live,
                        }
                    }
                    _ => ObjectsStageInput::Scanned(found),
                }
            }
            Scan::AtCheckpoint {
                reads,
                object_id,
                checkpoint,
            } => match reads.version_at_checkpoint(object_id, checkpoint).await? {
                // Every version of the object was written after the checkpoint.
                None => ObjectsStageInput::Scanned(None),
                // A live version has a live row, so the index answers a version-only read
                // without reading it.
                Some((version, ObjectStatus::Live)) if objects.version_only => {
                    ObjectsStageInput::Scanned(Some(Found::Version(version)))
                }
                Some((version, status)) => ObjectsStageInput::KnownVersion {
                    key: ObjectKey(object_id, version),
                    status,
                },
            },
        })
    }
}

/// What a lookup carries into its row reads: its answer as far as it is known before them. A
/// batch hands it to the `objects` stage; `GetObject` reads its row with `ObjectReads::rows`.
enum ObjectsStageInput {
    /// The row at the version the request asked for answers the lookup; without the row it is
    /// `NOT_FOUND`.
    RequestedRow(ObjectKey),
    /// A `version` lookup bounded by a checkpoint: the `objects_v2` row at `key` answers it if it
    /// was written by the end of `checkpoint`.
    WrittenByCheckpoint { key: ObjectKey, checkpoint: u64 },
    /// A scan found a version whose row must agree with `status` (see [`check_known_version`]).
    KnownVersion {
        key: ObjectKey,
        status: ObjectStatus,
    },
    /// The lookup's scan answered it; `None` makes it `NOT_FOUND`.
    Scanned(Option<Found>),
    /// The lookup fails with this error, without a read.
    Failed(RpcError),
}

impl ObjectsStageInput {
    /// The row the lookup still needs, if any.
    fn row_key(&self) -> Option<ObjectKey> {
        match self {
            ObjectsStageInput::RequestedRow(key)
            | ObjectsStageInput::WrittenByCheckpoint { key, .. }
            | ObjectsStageInput::KnownVersion { key, .. } => Some(*key),
            ObjectsStageInput::Scanned(_) | ObjectsStageInput::Failed(_) => None,
        }
    }

    /// The rows the lookup still needs.
    fn row_keys(&self) -> Vec<ObjectKey> {
        self.row_key().into_iter().collect()
    }

    /// The lookup's answer, given the rows the row reads returned for its keys, where `Ok(None)`
    /// means `NOT_FOUND`.
    fn complete(self, rows: &HashMap<ObjectKey, FoundRow>) -> Result<Option<Found>, RpcError> {
        let found = |key: &ObjectKey| rows.get(key).map(|row| &row.found);
        match self {
            ObjectsStageInput::RequestedRow(key) => Ok(found(&key).cloned()),
            ObjectsStageInput::WrittenByCheckpoint { key, checkpoint } => Ok(rows
                .get(&key)
                .filter(|row| row.written_at.is_some_and(|cp| cp <= checkpoint))
                .map(|row| row.found.clone())),
            ObjectsStageInput::KnownVersion { key, status } => {
                check_known_version(key, status, found(&key)).map(Some)
            }
            ObjectsStageInput::Scanned(found) => Ok(found),
            ObjectsStageInput::Failed(err) => Err(err),
        }
    }
}

/// Reads of object rows through a request's gated client, from the `objects` table, or from
/// `objects_v2` with `objects_v2`, live rows and tombstones alike: whole objects, or, with
/// `version_only`, just the versions of the live ones, read without the objects' contents. A
/// tombstone reads as the removal it records.
#[derive(Clone)]
struct ObjectReads {
    client: BigTableClient,
    version_only: bool,
    objects_v2: bool,
}

impl ObjectReads {
    /// The newest row of `object_id`, from one reverse scan of `objects`.
    async fn latest(&self, object_id: ObjectID) -> Result<Option<Found>, RpcError> {
        let with_contents = !self.version_only;
        // The scan runs to its end, so it finishes as completed rather than cut off.
        let rows: Vec<_> = self
            .client
            .object_versions_stream(
                object_id,
                SequenceNumber::MIN..=SequenceNumber::MAX,
                1,
                true,
                with_contents,
            )
            .await?
            .try_collect()
            .await?;
        Ok(rows
            .into_iter()
            .next()
            .map(|(version, row)| Found::from_row(version, row)))
    }

    /// The rows at the versions `keys` name, in one read; a key without a row has no entry.
    async fn rows(&self, keys: Vec<ObjectKey>) -> Result<HashMap<ObjectKey, FoundRow>, RpcError> {
        // The read runs to its end, so it finishes as completed rather than cut off.
        self.fetch(keys).await?.try_collect().await
    }
}

#[async_trait::async_trait]
impl CacheFetcher<ObjectKey, FoundRow> for ObjectReads {
    async fn fetch(
        &self,
        keys: Vec<ObjectKey>,
    ) -> Result<BoxStream<'static, Result<(ObjectKey, FoundRow), RpcError>>, RpcError> {
        let with_contents = !self.version_only;
        let rows = if self.objects_v2 {
            // Unfiltered, so one row serves every lookup of the request that names it, whatever
            // checkpoint bounds that lookup (see `ObjectsStageInput::WrittenByCheckpoint`).
            self.client
                .get_objects_v2_rows_stream(keys, None, with_contents)
                .await?
                .map_ok(|(key, row)| {
                    let found = Found::from_row(key.1, row.row);
                    let written_at = Some(row.checkpoint);
                    (key, FoundRow { found, written_at })
                })
                .boxed()
        } else {
            self.client
                .get_object_rows_stream(keys, with_contents)
                .await?
                .map_ok(|(key, row)| {
                    let found = Found::from_row(key.1, row);
                    (
                        key,
                        FoundRow {
                            found,
                            written_at: None,
                        },
                    )
                })
                .boxed()
        };
        Ok(rows.map_err(RpcError::from).boxed())
    }
}

/// How a request's lookups that pick their version by a bound read, all from `objects_v2`, at
/// the served height.
///
/// `objects_v2` hides rows written above a checkpoint with a timestamp-range filter, but a scan
/// for an object's newest version as of a checkpoint still reads, on the server, every version the
/// object got after that checkpoint. Its reads are therefore bounded only near the served height:
/// a `max_version` read selects among versions written by the served height and then checks the
/// selected row's checkpoint, and a `version` read bounded by `at_checkpoint` is a multi-get. An
/// `at_checkpoint` read alone can name any past checkpoint, so it finds its version in the
/// version index, which is keyed by checkpoint, and then reads that row.
pub(super) struct BoundedReads {
    served_height: ServedHeight,
    /// Split latest discovery from contents only when a second read can reuse the point
    /// cache and is guaranteed to see the same committed versions as the first.
    split_latest: bool,
    /// The version index, for the lookups that read it; `None` when no lookup of the request
    /// does.
    version_index: Option<Arc<AtCheckpointReads>>,
}

impl BoundedReads {
    /// The version index reads, for a lookup that reads the index.
    fn version_index(&self) -> Result<&Arc<AtCheckpointReads>, RpcError> {
        self.version_index.as_ref().ok_or_else(|| {
            RpcError::new(
                tonic::Code::Internal,
                "a lookup that reads the version index has no version index reads",
            )
        })
    }
}

/// What a request's reads of the version index run with: the served height that bounds them, and
/// a cache that reads each `(object_id, checkpoint)` at most once per request, through the
/// request's gated client.
pub(super) struct AtCheckpointReads {
    pub(super) served_height: ServedHeight,
    versions: Arc<RequestCache<(ObjectID, u64), (SequenceNumber, ObjectStatus)>>,
}

impl KvRpcServer {
    /// How the lookups of a request that pick their versions by `selectors` read at the served
    /// height. With `objects_v2`, every request's lookups are bounded by it, latest and
    /// exact-version reads included: `objects_v2` rows carry the checkpoint that wrote them, so
    /// the bound costs no read. Without it, `None` for a request whose lookups are all latest or
    /// exact-version reads, which read the newest rows of `objects`, and `Unimplemented` /
    /// `NOT_SERVED_HERE` (cause `disabled_by_config`) for any other, as
    /// [`Self::at_checkpoint_reads`] says. `Unavailable` if the request was admitted without a
    /// served height.
    fn bounded_reads(
        &self,
        client: BigTableClient,
        served_height: Result<ServedHeight, RpcError>,
        selectors: impl IntoIterator<Item = ObjectSelector>,
    ) -> Result<Option<BoundedReads>, RpcError> {
        let mut bounded = self.alpha_features.objects_v2;
        let mut reads_version_index = false;
        for selector in selectors {
            bounded |= selector.selects_version_by_bound();
            reads_version_index |= matches!(selector, ObjectSelector::AtCheckpoint(_));
        }
        if !bounded {
            return Ok(None);
        }
        let served_height = self.objects_v2_served_height(served_height)?;
        Ok(Some(BoundedReads {
            served_height,
            split_latest: self.read_cache_uses_progress,
            version_index: reads_version_index
                .then(|| Arc::new(AtCheckpointReads::new(client, served_height))),
        }))
    }

    /// `Unimplemented` / `NOT_SERVED_HERE` (cause `disabled_by_config`) unless `objects_v2` is
    /// enabled, which serves object reads bounded by a checkpoint or a version and
    /// `ListObjectVersions`; otherwise the version index reads go through `client`, the request's
    /// gated client, at `served_height`, the height the request was admitted at (`Unavailable`
    /// if it had none).
    pub(super) fn at_checkpoint_reads(
        &self,
        client: BigTableClient,
        served_height: Result<ServedHeight, RpcError>,
    ) -> Result<AtCheckpointReads, RpcError> {
        let served_height = self.objects_v2_served_height(served_height)?;
        Ok(AtCheckpointReads::new(client, served_height))
    }

    /// `served_height`, the height a read bounded by a checkpoint or a version runs at, or the
    /// refusal of [`Self::at_checkpoint_reads`] without `objects_v2`.
    fn objects_v2_served_height(
        &self,
        served_height: Result<ServedHeight, RpcError>,
    ) -> Result<ServedHeight, RpcError> {
        if !self.alpha_features.objects_v2 {
            return Err(not_served_here(
                NotServedHereCause::DisabledByConfig,
                "object reads bounded by a checkpoint or a version, and ListObjectVersions, need \
                 objects_v2, which is not enabled on this instance",
            ));
        }
        served_height
    }
}

impl AtCheckpointReads {
    fn new(client: BigTableClient, served_height: ServedHeight) -> Self {
        Self {
            served_height,
            versions: RequestCache::new(Arc::new(VersionIndexReads { client })),
        }
    }

    /// The version and status `object_id` had at the end of `checkpoint`. The first call for an
    /// `(object_id, checkpoint)` starts reading it at once, in a task the cache owns, so the read
    /// runs and returns its permit whether or not the returned future is polled; later calls share
    /// that read.
    pub(super) fn version_at_checkpoint(
        &self,
        object_id: ObjectID,
        checkpoint: u64,
    ) -> CachedValue<(SequenceNumber, ObjectStatus)> {
        let key = (object_id, checkpoint);
        let mut reservation = self.versions.reserve(&[key]);
        if reservation.is_unread(&key) {
            // The read's end needs no wait: its value arrives through the reservation.
            let _read_end = self.versions.read(reservation.take_unread(&[key]));
        }
        reservation.value(&key)
    }
}

/// Reads of `object_versions_by_checkpoint` through a request's gated client: one scan per
/// `(object_id, checkpoint)`, because BigTable cannot return the newest row of several ranges in
/// one `ReadRows` (`rows_limit` covers the whole request).
struct VersionIndexReads {
    client: BigTableClient,
}

#[async_trait::async_trait]
impl CacheFetcher<(ObjectID, u64), (SequenceNumber, ObjectStatus)> for VersionIndexReads {
    async fn fetch(
        &self,
        keys: Vec<(ObjectID, u64)>,
    ) -> Result<
        BoxStream<'static, Result<((ObjectID, u64), (SequenceNumber, ObjectStatus)), RpcError>>,
        RpcError,
    > {
        let client = self.client.clone();
        Ok(stream::iter(keys)
            .then(move |(object_id, checkpoint)| {
                let client = client.clone();
                async move {
                    let version = client
                        .get_object_version_at_checkpoint(object_id, checkpoint)
                        .await?;
                    Ok::<_, RpcError>(version.map(|version| ((object_id, checkpoint), version)))
                }
            })
            .try_filter_map(|row| future::ready(Ok(row)))
            .boxed())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mysten_common::ZipDebugEqIteratorExt;
    use sui_indexer_alt_framework_store_traits::CommitterWatermark;
    use sui_kvstore::tables::object_versions_by_checkpoint;
    use sui_kvstore::tables::objects;
    use sui_kvstore::tables::objects_v2;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_rpc::proto::sui::rpc::v2::get_object_result;
    use sui_types::base_types::ObjectID;
    use sui_types::base_types::SuiAddress;
    use sui_types::digests::TransactionDigest;
    use sui_types::object::Owner;

    use super::*;
    use crate::AlphaFeatures;
    use crate::StageConfig;
    use crate::StagesConfig;
    use crate::v2::test_utils::OBJECTS_V2;
    use crate::v2::test_utils::checkpoint_cell_timestamp_micros;
    use crate::v2::test_utils::insert_history;
    use crate::v2::test_utils::mask;
    use crate::v2::test_utils::start_kv_rpc;
    use crate::v2::test_utils::start_kv_rpc_at_heights;
    use crate::v2::test_utils::start_kv_rpc_with_request_concurrency;

    /// For each read of the `table` rows table, `objects` or `objects_v2`, since the last clear,
    /// whether it asked for live objects' contents to be stripped, keeping tombstones whole.
    async fn row_reads_stripped(mock: &MockBigtableServer, table: &str) -> Vec<bool> {
        mock.read_rows_calls()
            .await
            .into_iter()
            .filter(|call| call.table == table)
            .map(|call| call.values_stripped_in == [objects::col::OBJECT.as_bytes()])
            .collect()
    }

    #[tokio::test]
    async fn latest_contents_stay_in_one_scan_without_consistent_reads() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.unwrap();
        let mut server = start_kv_rpc(addr, StagesConfig::default(), OBJECTS_V2).await;
        server.client = server.client.with_read_cache(1 << 20);
        let id = ObjectID::random();
        insert_history(&mock, id, &[(1, 2, ObjectStatus::Live)]).await;
        let mut req = selector_request(id, None, None, None);
        req.read_mask = Some(mask(&["contents"]));
        let response = get_object(&server, server.admitted_request(req))
            .await
            .unwrap();
        assert!(response.object.unwrap().contents.is_some());
        assert_eq!(row_reads_stripped(&mock, objects_v2::NAME).await, [false]);
        mock_server.abort();
    }

    #[tokio::test]
    async fn latest_contents_reuse_exact_rows_across_served_heights() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.unwrap();
        let id = ObjectID::random();
        let other = ObjectID::random();
        insert_history(
            &mock,
            id,
            &[
                (1, 2, ObjectStatus::Live),
                (3, 5, ObjectStatus::Live),
                (4, 6, ObjectStatus::Deleted),
            ],
        )
        .await;
        insert_history(&mock, other, &[(1, 7, ObjectStatus::Live)]).await;
        let server = KvRpcServer::new_local_with_config(
            addr.to_string(),
            "test".into(),
            None,
            crate::ReadCacheConfig {
                capacity_bytes: 1 << 20,
                consistent_reads: true,
                disk: None,
            },
            crate::LedgerHistoryConfig::default(),
            1,
            Duration::from_secs(1),
            StagesConfig::default(),
            crate::WatermarkSource::IndexerStreams(vec![]),
            OBJECTS_V2,
        )
        .await
        .unwrap();
        let advance = |height| {
            let watermarks = server
                .served_pipelines
                .watermarks(|_| {
                    Some(CommitterWatermark {
                        checkpoint_hi_inclusive: height,
                        timestamp_ms_hi_inclusive: height * 1000,
                        ..Default::default()
                    })
                })
                .unwrap();
            server.publish_watermarks(watermarks);
        };
        let contents = mask(&["object_id", "version", "contents"]);
        let latest = |id| selector_request(id, None, None, None);
        let get = async |mut req: GetObjectRequest| {
            mock.clear_read_rows_calls().await;
            req.read_mask = Some(contents.clone());
            get_object(&server, server.admitted_request(req)).await
        };
        let key =
            |id, version| objects_v2::encode_key(&ObjectKey(id, SequenceNumber::from_u64(version)));
        let table = objects_v2::NAME;

        advance(1);
        let cold = get(latest(id)).await.unwrap().object.unwrap();
        assert_eq!(cold.version, Some(2));
        assert!(cold.contents.is_some());
        assert_eq!(row_reads_stripped(&mock, table).await, [true, false]);
        let calls = mock.read_rows_calls().await;
        assert_eq!(calls[0].row_ranges.len(), 1);
        assert_eq!(calls[0].rows_limit, 1);
        assert_eq!(calls[1].row_keys, [key(id, 2)]);
        for req in [latest(id), selector_request(id, Some(2), None, None)] {
            assert_eq!(get(req).await.unwrap().object.as_ref(), Some(&cold));
            assert!(mock.read_rows_calls().await.is_empty());
        }

        // Advancing the bound invalidates the latest answer, not version 2's contents.
        advance(2);
        assert_eq!(get(latest(id)).await.unwrap().object.as_ref(), Some(&cold));
        assert_eq!(row_reads_stripped(&mock, table).await, [true]);

        // A version-only lookup discovers the mutation without fetching its contents.
        advance(3);
        mock.clear_read_rows_calls().await;
        let mut req = latest(id);
        req.read_mask = Some(mask(&["version"]));
        assert_eq!(
            single_outcome(get_object(&server, server.admitted_request(req)).await),
            Ok(5)
        );
        assert_eq!(row_reads_stripped(&mock, table).await, [true]);

        // One permit, duplicate latest lookups, and an exact lookup of the same live version.
        mock.clear_read_rows_calls().await;
        let mut batch = BatchGetObjectsRequest::default();
        batch.read_mask = Some(contents.clone());
        batch.requests = vec![
            latest(id),
            latest(other),
            latest(id),
            selector_request(id, Some(5), None, None),
        ];
        let items = batch_get_objects(&server, server.admitted_request(batch))
            .await
            .unwrap()
            .objects;
        for (item, version) in items.iter().zip_debug_eq([5, 7, 5, 5]) {
            assert_eq!(item.object().version, Some(version));
            assert!(item.object().contents.is_some());
        }
        let calls = mock.read_rows_calls().await;
        let mut keys = Vec::new();
        let mut scans = 0;
        for call in calls {
            assert_eq!(call.table, table);
            if call.row_ranges.is_empty() {
                assert!(call.values_stripped_in.is_empty());
                keys.extend(call.row_keys);
            } else {
                assert_eq!(call.values_stripped_in, [objects::col::OBJECT.as_bytes()]);
                scans += 1;
            }
        }
        assert_eq!(scans, 1);
        keys.sort();
        let mut expected = [key(id, 5), key(other, 7)];
        expected.sort();
        assert_eq!(keys, expected);

        // An explicit version ceiling still gets its contents directly from the scan.
        let bounded = get(selector_request(id, None, Some(4), None))
            .await
            .unwrap();
        assert_eq!(bounded.object.as_ref(), Some(&cold));
        assert_eq!(row_reads_stripped(&mock, table).await, [false]);

        advance(4);
        assert_eq!(
            single_removal_outcome(get(latest(id)).await),
            Err(Some((6, "DELETED".into())))
        );
        assert_eq!(row_reads_stripped(&mock, table).await, [true]);
        assert_eq!(
            single_removal_outcome(get(latest(ObjectID::random())).await),
            Err(None)
        );
        assert_eq!(row_reads_stripped(&mock, table).await, [true]);
        mock_server.abort();
    }

    /// A read mask that asks for no field beyond `object_id` and `version`, including one that
    /// names only `version` and an empty one, never reads object contents: the latest,
    /// exact-version and `max_version` reads fetch only `objects_v2` row keys, and `at_checkpoint`
    /// reads are answered by the version index without a row read. Like a read of the object, the
    /// answer always carries both `object_id` and `version`, and nothing else.
    #[tokio::test]
    async fn test_version_only_masks_skip_object_contents() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), OBJECTS_V2).await;

        // One object, live at version 2 from checkpoint 4 and at version 3 from checkpoint 5.
        let id = ObjectID::random();
        insert_history(
            &mock,
            id,
            &[(4, 2, ObjectStatus::Live), (5, 3, ObjectStatus::Live)],
        )
        .await;

        // Latest, exact version, and at checkpoint 7.
        let selectors = [(None, None), (Some(3), None), (None, Some(7))];
        let request = |(version, at_checkpoint): (Option<u64>, Option<u64>), paths: &[&str]| {
            let mut req = GetObjectRequest::default();
            req.object_id = Some(id.to_canonical_string(true));
            req.version = version;
            req.at_checkpoint = at_checkpoint;
            req.read_mask = Some(mask(paths));
            req
        };

        let mut expected = ProtoObject::default();
        expected.object_id = Some(id.to_canonical_string(true));
        expected.version = Some(3);
        for paths in [&["object_id", "version"][..], &["version"], &[]] {
            mock.clear_read_rows_calls().await;
            for selector in selectors {
                let rendered =
                    get_object(&kv_rpc, kv_rpc.admitted_request(request(selector, paths)))
                        .await
                        .unwrap()
                        .object
                        .unwrap();
                assert_eq!(rendered, expected, "{selector:?} {paths:?}");
            }
            let mut batch = BatchGetObjectsRequest::default();
            batch.requests = selectors.map(|selector| request(selector, &[])).to_vec();
            batch.read_mask = Some(mask(paths));
            for item in batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
                .await
                .unwrap()
                .objects
            {
                assert_eq!(item.object(), &expected, "{item:?} {paths:?}");
            }
            // Latest and exact version, once each for the single reads and the batch; none for
            // `at_checkpoint`.
            assert_eq!(
                row_reads_stripped(&mock, objects_v2::NAME).await,
                [true; 4],
                "version-only reads fetch only row keys: {paths:?}",
            );
        }

        // `max_version` 2 at checkpoint 7 scans `objects_v2` down from version 2.
        let version_only = ["object_id", "version"];
        let below = |paths: &[&str]| {
            let mut req = request((None, Some(7)), paths);
            req.max_version = Some(2);
            req
        };
        mock.clear_read_rows_calls().await;
        let rendered = get_object(&kv_rpc, kv_rpc.admitted_request(below(&version_only)))
            .await
            .unwrap()
            .object
            .unwrap();
        assert_eq!(rendered.version, Some(2));
        let mut batch = BatchGetObjectsRequest::default();
        batch.requests = vec![below(&[])];
        batch.read_mask = Some(mask(&version_only));
        let objects = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
            .await
            .unwrap()
            .objects;
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].object().version, Some(2), "{:?}", objects[0]);
        assert_eq!(
            row_reads_stripped(&mock, objects_v2::NAME).await,
            [true; 2],
            "version-only `max_version` scans fetch only row keys",
        );

        mock_server.abort();
    }

    /// A read mask that needs no object contents answers a deleted object as `NOT_FOUND`, like a
    /// read of its contents does, both latest and at the version that deleted it.
    #[tokio::test]
    async fn test_version_only_reads_of_deleted_object_are_not_found() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), AlphaFeatures::default()).await;

        // Live at version 1, deleted at version 2.
        let id = ObjectID::random();
        let live = SequenceNumber::from_u64(1);
        let object = Object::with_id_owner_version_for_testing(
            id,
            live,
            Owner::AddressOwner(SuiAddress::ZERO),
        );
        mock.insert_row(
            objects::NAME,
            objects::encode_key(&ObjectKey(id, live)),
            objects::encode(&object).unwrap(),
        )
        .await;
        mock.insert_row(
            objects::NAME,
            objects::encode_key(&ObjectKey(id, SequenceNumber::from_u64(2))),
            objects::encode_tombstone(ObjectStatus::Deleted, &TransactionDigest::random()).unwrap(),
        )
        .await;

        let request = |version: Option<u64>| {
            let mut req = GetObjectRequest::default();
            req.object_id = Some(id.to_canonical_string(true));
            req.version = version;
            req
        };
        let version_only = ["object_id", "version"];
        for paths in [&version_only[..], &["object_id", "version", "digest"]] {
            for version in [None, Some(2)] {
                let mut req = request(version);
                req.read_mask = Some(mask(paths));
                let status: tonic::Status = get_object(&kv_rpc, kv_rpc.admitted_request(req))
                    .await
                    .unwrap_err()
                    .into();
                assert_eq!(
                    status.code(),
                    tonic::Code::NotFound,
                    "{version:?} {paths:?}"
                );
            }
            let mut req = request(Some(1));
            req.read_mask = Some(mask(paths));
            let found = get_object(&kv_rpc, kv_rpc.admitted_request(req))
                .await
                .unwrap()
                .object
                .unwrap();
            assert_eq!(found.version, Some(1), "{paths:?}");
        }

        let mut batch = BatchGetObjectsRequest::default();
        batch.requests = vec![request(None), request(Some(2)), request(Some(1))];
        batch.read_mask = Some(mask(&version_only));
        let items = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
            .await
            .unwrap()
            .objects;
        assert_eq!(
            items[0].error().code,
            tonic::Code::NotFound as i32,
            "latest"
        );
        assert_eq!(items[1].error().code, tonic::Code::NotFound as i32, "at 2");
        assert_eq!(items[2].object().version, Some(1), "at 1");

        mock_server.abort();
    }

    /// An `at_checkpoint` read is `INTERNAL`, alone and in a batch, when the `objects_v2` row at
    /// the version the version index names is not the entry the index records: the row is
    /// missing, a tombstone where the index records a live version, a live object where it
    /// records a removal, or a removal of the other kind. A read that names the version, with or
    /// without `at_checkpoint`, reads the row without the index and answers what the row holds.
    #[tokio::test]
    async fn test_at_checkpoint_entry_disagreeing_with_objects_v2_is_internal() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), OBJECTS_V2).await;
        let version = SequenceNumber::from_u64(3);
        let contents = ["object_id", "version", "digest"];
        let deleted: RemovalOutcome = Err(Some((3, "DELETED".to_owned())));

        // For each object: the status the index records at version 3 from checkpoint 5, the
        // status of the `objects_v2` row at version 3, written in checkpoint 5, if there is one,
        // and what a read that names version 3 answers.
        for (indexed, row, row_outcome) in [
            (ObjectStatus::Live, None, Err(None)),
            (
                ObjectStatus::Live,
                Some(ObjectStatus::Deleted),
                deleted.clone(),
            ),
            (ObjectStatus::Deleted, Some(ObjectStatus::Live), Ok(3)),
            (ObjectStatus::Wrapped, Some(ObjectStatus::Deleted), deleted),
        ] {
            let context = format!("index {indexed:?}, row {row:?}");
            let id = ObjectID::random();
            mock.insert_row(
                object_versions_by_checkpoint::NAME,
                object_versions_by_checkpoint::encode_key(&id, 5),
                object_versions_by_checkpoint::encode(version, indexed),
            )
            .await;
            let row_key = objects_v2::encode_key(&ObjectKey(id, version));
            let written_at = checkpoint_cell_timestamp_micros(5);
            match row {
                None => {}
                Some(ObjectStatus::Live) => {
                    let object = Object::with_id_owner_version_for_testing(
                        id,
                        version,
                        Owner::AddressOwner(SuiAddress::ZERO),
                    );
                    let cells = objects::encode(&object).unwrap();
                    mock.insert_row_at(objects_v2::NAME, row_key, cells, written_at)
                        .await;
                }
                Some(removed) => {
                    let cells =
                        objects::encode_tombstone(removed, &TransactionDigest::random()).unwrap();
                    mock.insert_row_at(objects_v2::NAME, row_key, cells, written_at)
                        .await;
                }
            }

            let at_checkpoint = selector_request(id, None, None, Some(7));
            let row_reads = [
                selector_request(id, Some(3), None, None),
                selector_request(id, Some(3), None, Some(7)),
            ];
            let mut req = at_checkpoint.clone();
            req.read_mask = Some(mask(&contents));
            assert_eq!(
                single_outcome(get_object(&kv_rpc, kv_rpc.admitted_request(req)).await),
                Err(tonic::Code::Internal),
                "{context}"
            );
            for req in &row_reads {
                let mut req = req.clone();
                req.read_mask = Some(mask(&contents));
                let outcome = single_removal_outcome(
                    get_object(&kv_rpc, kv_rpc.admitted_request(req.clone())).await,
                );
                assert_eq!(outcome, row_outcome, "{context}: {req:?}");
            }

            let mut batch = BatchGetObjectsRequest::default();
            batch.requests = std::iter::once(at_checkpoint).chain(row_reads).collect();
            batch.read_mask = Some(mask(&contents));
            let items = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
                .await
                .unwrap()
                .objects;
            assert_eq!(
                batch_outcome(&items[0]),
                Err(tonic::Code::Internal),
                "{context}"
            );
            for item in &items[1..] {
                assert_eq!(
                    batch_removal_outcome(item),
                    row_outcome,
                    "{context}: {item:?}"
                );
            }
        }

        mock_server.abort();
    }

    /// With `objects_v2`, a removal's tombstone row is required. A read that resolves to a
    /// removal fails if its `objects_v2` row cannot be read, alone and with its whole batch, as
    /// any failed read does. An `at_checkpoint` read is `INTERNAL`, alone and as a batch item, if
    /// the version index records the removal but `objects_v2` has no tombstone there. A latest or
    /// exact-version read that lands on a tombstone answers `NOT_FOUND` with an `OBJECT_REMOVED`
    /// detail with `objects_v2`, and plain `NOT_FOUND` without it.
    #[tokio::test]
    async fn test_removal_tombstones_are_required_with_objects_v2() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), OBJECTS_V2).await;

        // Each object is created at version 2 in checkpoint 1, deleted at 6 in checkpoint 5, and
        // created again at 8 in checkpoint 7: version 6, alone and with `at_checkpoint` 5,
        // `at_checkpoint` 5 alone, and `max_version` 7 at checkpoint 5 each read the deletion's
        // tombstone row.
        let history = [
            (1, 2, ObjectStatus::Live),
            (5, 6, ObjectStatus::Deleted),
            (7, 8, ObjectStatus::Live),
        ];
        let removal_reads = |id| {
            [
                selector_request(id, Some(6), None, None),
                selector_request(id, Some(6), None, Some(5)),
                selector_request(id, None, None, Some(5)),
                selector_request(id, None, Some(7), Some(5)),
            ]
        };
        // A tombstone row that cannot be decoded.
        let unreadable = ObjectID::random();
        insert_history(&mock, unreadable, &history).await;
        mock.insert_row_at(
            objects_v2::NAME,
            objects_v2::encode_key(&ObjectKey(unreadable, SequenceNumber::from_u64(6))),
            [(objects::col::STATUS, vec![1u8, 2].into())],
            checkpoint_cell_timestamp_micros(5),
        )
        .await;
        // No `objects_v2` rows at all: only the version index records the history.
        let missing = ObjectID::random();
        for &(checkpoint, version, status) in &history {
            mock.insert_row(
                object_versions_by_checkpoint::NAME,
                object_versions_by_checkpoint::encode_key(&missing, checkpoint),
                object_versions_by_checkpoint::encode(SequenceNumber::from_u64(version), status),
            )
            .await;
        }
        // An object with the same history and every row in place.
        let recreated = ObjectID::random();
        insert_history(&mock, recreated, &history).await;
        let live = selector_request(recreated, None, None, Some(7));

        for req in removal_reads(unreadable) {
            let outcome =
                single_outcome(get_object(&kv_rpc, kv_rpc.admitted_request(req.clone())).await);
            assert!(
                matches!(outcome, Err(code) if code != tonic::Code::NotFound),
                "{req:?}: {outcome:?}"
            );
            let mut batch = BatchGetObjectsRequest::default();
            batch.requests = vec![req.clone(), live.clone()];
            assert!(
                batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
                    .await
                    .is_err(),
                "{req:?}"
            );
        }

        let cases = [
            (live, Ok(8)),
            (
                selector_request(missing, None, None, Some(5)),
                Err(tonic::Code::Internal),
            ),
        ];
        for (req, expected) in &cases {
            let outcome =
                single_outcome(get_object(&kv_rpc, kv_rpc.admitted_request(req.clone())).await);
            assert_eq!(&outcome, expected, "GetObject {req:?}");
        }
        let mut batch = BatchGetObjectsRequest::default();
        batch.requests = cases.iter().map(|(req, _)| req.clone()).collect();
        let items = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
            .await
            .unwrap()
            .objects;
        for (item, (req, expected)) in items.iter().zip_debug_eq(&cases) {
            assert_eq!(&batch_outcome(item), expected, "BatchGetObjects {req:?}");
        }

        let removed = ObjectID::random();
        insert_history(
            &mock,
            removed,
            &[(1, 2, ObjectStatus::Live), (5, 6, ObjectStatus::Deleted)],
        )
        .await;
        for (alpha_features, expected) in [
            (OBJECTS_V2, Err(Some((6, "DELETED".to_owned())))),
            (AlphaFeatures::default(), Err(None)),
        ] {
            let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), alpha_features).await;
            for req in [
                selector_request(removed, None, None, None),
                selector_request(removed, Some(6), None, None),
            ] {
                let context = format!("{alpha_features:?} {req:?}");
                let outcome = single_removal_outcome(
                    get_object(&kv_rpc, kv_rpc.admitted_request(req.clone())).await,
                );
                assert_eq!(outcome, expected, "GetObject {context}");
                let mut batch = BatchGetObjectsRequest::default();
                batch.requests = vec![req];
                let items = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
                    .await
                    .unwrap()
                    .objects;
                assert_eq!(
                    batch_removal_outcome(&items[0]),
                    expected,
                    "BatchGetObjects {context}"
                );
            }
        }

        mock_server.abort();
    }

    /// An `at_checkpoint` read whose version index read fails fails the request, alone and with
    /// its whole batch, as any failed read does, even though the object's `objects_v2` row reads
    /// fine.
    #[tokio::test]
    async fn test_failed_version_index_read_fails_the_batch() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), OBJECTS_V2).await;

        // `broken` has its `objects_v2` row at version 3, written in checkpoint 5, but its version
        // index row at checkpoint 5 cannot be decoded. `healthy` is live at version 1 from
        // checkpoint 1.
        let broken = ObjectID::random();
        let version = SequenceNumber::from_u64(3);
        mock.insert_row_at(
            objects_v2::NAME,
            objects_v2::encode_key(&ObjectKey(broken, version)),
            objects::encode(&Object::with_id_owner_version_for_testing(
                broken,
                version,
                Owner::AddressOwner(SuiAddress::ZERO),
            ))
            .unwrap(),
            checkpoint_cell_timestamp_micros(5),
        )
        .await;
        mock.insert_row(
            object_versions_by_checkpoint::NAME,
            object_versions_by_checkpoint::encode_key(&broken, 5),
            [(
                object_versions_by_checkpoint::col::VERSION,
                vec![1u8, 2].into(),
            )],
        )
        .await;
        let healthy = ObjectID::random();
        insert_history(&mock, healthy, &[(1, 1, ObjectStatus::Live)]).await;

        let req = selector_request(broken, None, None, Some(7));
        let outcome =
            single_outcome(get_object(&kv_rpc, kv_rpc.admitted_request(req.clone())).await);
        assert!(
            matches!(outcome, Err(code) if code != tonic::Code::NotFound),
            "{outcome:?}"
        );

        let mut batch = BatchGetObjectsRequest::default();
        batch.requests = vec![selector_request(healthy, None, None, None), req];
        let result = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch)).await;
        assert!(
            result.is_err(),
            "{:?}",
            result.ok().map(|response| response.objects)
        );

        mock_server.abort();
    }

    /// A `GetObjectRequest` for `id` with the given selector fields.
    fn selector_request(
        id: ObjectID,
        version: Option<u64>,
        max_version: Option<u64>,
        at_checkpoint: Option<u64>,
    ) -> GetObjectRequest {
        let mut req = GetObjectRequest::default();
        req.object_id = Some(id.to_canonical_string(true));
        req.version = version;
        req.max_version = max_version;
        req.at_checkpoint = at_checkpoint;
        req
    }

    /// The version a `GetObject` call returned, or its error code.
    fn single_outcome(result: Result<GetObjectResponse, RpcError>) -> Result<u64, tonic::Code> {
        match result {
            Ok(response) => Ok(response.object.unwrap().version.unwrap()),
            Err(err) => Err(tonic::Status::from(err).code()),
        }
    }

    /// The version a `BatchGetObjects` item returned, or its error code.
    fn batch_outcome(item: &GetObjectResult) -> Result<u64, tonic::Code> {
        match &item.result {
            Some(get_object_result::Result::Object(object)) => Ok(object.version.unwrap()),
            Some(get_object_result::Result::Error(status)) => Err(tonic::Code::from(status.code)),
            other => panic!("unexpected batch result {other:?}"),
        }
    }

    /// How a read ended: the version it found, or `NOT_FOUND` with the removal its
    /// `OBJECT_REMOVED` detail describes, if it has one, as `(removedVersion, removalKind)`.
    type RemovalOutcome = Result<u64, Option<(u64, String)>>;

    /// The [`RemovalOutcome`] of a read that failed with `status`.
    fn removal_outcome(status: &sui_rpc::proto::google::rpc::Status) -> RemovalOutcome {
        use sui_rpc::proto::google::rpc::ErrorInfo;
        use sui_rpc_api::ErrorReason;

        assert_eq!(status.code, tonic::Code::NotFound as i32, "{status:?}");
        let Some(info) = status
            .details
            .iter()
            .find_map(|detail| detail.to_msg::<ErrorInfo>().ok())
        else {
            return Err(None);
        };
        assert_eq!(info.reason, ErrorReason::ObjectRemoved.as_str_name());
        assert_eq!(info.domain, ErrorReason::DOMAIN);
        Err(Some((
            info.metadata["removedVersion"].parse().unwrap(),
            info.metadata["removalKind"].clone(),
        )))
    }

    /// The [`RemovalOutcome`] of a `GetObject` call.
    fn single_removal_outcome(result: Result<GetObjectResponse, RpcError>) -> RemovalOutcome {
        match result {
            Ok(response) => Ok(response.object.unwrap().version.unwrap()),
            Err(err) => removal_outcome(&err.into_status_proto()),
        }
    }

    /// The [`RemovalOutcome`] of a `BatchGetObjects` item.
    fn batch_removal_outcome(item: &GetObjectResult) -> RemovalOutcome {
        match &item.result {
            Some(get_object_result::Result::Object(object)) => Ok(object.version.unwrap()),
            Some(get_object_result::Result::Error(status)) => removal_outcome(status),
            other => panic!("unexpected batch result {other:?}"),
        }
    }

    /// A read that resolves to a deletion or wrap answers `NOT_FOUND` with an `OBJECT_REMOVED`
    /// detail naming the removal's version and kind, from tombstones that record no removing
    /// transaction; a read of a never-existed object, or one bounded by `at_checkpoint` whose
    /// resolved version was written after the checkpoint, answers plain `NOT_FOUND`, as Postgres
    /// does. Latest, exact-version, `max_version` and `at_checkpoint` reads, alone and combined,
    /// single and in one batch with live and never-existed items, with and without object
    /// contents.
    #[tokio::test]
    async fn test_removed_objects_report_their_removal() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");

        // Created at version 2 in checkpoint 1, mutated at 4 in checkpoint 3, wrapped at 6 in
        // checkpoint 5, unwrapped at 8 in checkpoint 7, and deleted at 9 in checkpoint 10.
        let id = ObjectID::random();
        let never_existed = ObjectID::random();
        let history = [
            (1, 2, ObjectStatus::Live),
            (3, 4, ObjectStatus::Live),
            (5, 6, ObjectStatus::Wrapped),
            (7, 8, ObjectStatus::Live),
            (10, 9, ObjectStatus::Deleted),
        ];
        insert_history(&mock, id, &history).await;

        // The outcome of reading `entry` of the history: its version if live, else its removal.
        let outcome = |entry: Option<&(u64, u64, ObjectStatus)>| {
            let Some(&(_, version, status)) = entry else {
                return Err(None);
            };
            let kind = match status {
                ObjectStatus::Live => return Ok(version),
                ObjectStatus::Deleted => "DELETED",
                ObjectStatus::Wrapped => "WRAPPED",
            };
            Err(Some((version, kind.to_owned())))
        };
        // The served height is 10, so every change counts toward `max_version`.
        let written_by =
            |checkpoint: Option<u64>, changed_at: u64| checkpoint.is_none_or(|cp| changed_at <= cp);

        let mut cases = vec![
            (
                selector_request(id, None, None, None),
                outcome(history.last()),
            ),
            (selector_request(never_existed, None, None, None), Err(None)),
            (
                selector_request(never_existed, Some(1), None, None),
                Err(None),
            ),
            (
                selector_request(never_existed, None, Some(5), None),
                Err(None),
            ),
            (
                selector_request(never_existed, None, None, Some(10)),
                Err(None),
            ),
        ];
        for checkpoint in 0..=10 {
            let at_checkpoint = history.iter().rfind(|entry| entry.0 <= checkpoint);
            cases.push((
                selector_request(id, None, None, Some(checkpoint)),
                outcome(at_checkpoint),
            ));
        }
        for version in 0..=10 {
            for at_checkpoint in std::iter::once(None).chain((0..=10).map(Some)) {
                let exact = history
                    .iter()
                    .find(|entry| entry.1 == version)
                    .filter(|entry| written_by(at_checkpoint, entry.0));
                cases.push((
                    selector_request(id, Some(version), None, at_checkpoint),
                    outcome(exact),
                ));
                let newest = history
                    .iter()
                    .rfind(|entry| entry.1 <= version)
                    .filter(|entry| written_by(at_checkpoint, entry.0));
                cases.push((
                    selector_request(id, None, Some(version), at_checkpoint),
                    outcome(newest),
                ));
            }
        }
        // Both kinds are covered.
        for removed in [6, 9] {
            assert!(
                cases
                    .iter()
                    .any(|(_, expected)| matches!(expected, Err(Some((v, ..))) if *v == removed))
            );
        }

        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), OBJECTS_V2).await;
        for paths in [
            &["object_id", "version"][..],
            &["object_id", "version", "digest"],
        ] {
            for (req, expected) in &cases {
                let mut req = req.clone();
                req.read_mask = Some(mask(paths));
                let outcome = single_removal_outcome(
                    get_object(&kv_rpc, kv_rpc.admitted_request(req.clone())).await,
                );
                assert_eq!(&outcome, expected, "GetObject {req:?}");
            }

            let mut batch = BatchGetObjectsRequest::default();
            batch.requests = cases.iter().map(|(req, _)| req.clone()).collect();
            batch.read_mask = Some(mask(paths));
            let items = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
                .await
                .unwrap()
                .objects;
            for (item, (req, expected)) in items.iter().zip_debug_eq(&cases) {
                assert_eq!(
                    &batch_removal_outcome(item),
                    expected,
                    "BatchGetObjects {req:?} {paths:?}"
                );
            }
        }

        // A latest or exact-version read lands on the tombstone row, so a removal costs it no
        // extra read. An `at_checkpoint` read learns the removal from the version index and reads
        // only the tombstone row, which must agree with the index.
        for (version, at_checkpoint) in [(None, None), (Some(9), None), (None, Some(10))] {
            mock.clear_read_rows_calls().await;
            let req = selector_request(id, version, None, at_checkpoint);
            get_object(&kv_rpc, kv_rpc.admitted_request(req))
                .await
                .unwrap_err();
            assert_eq!(
                row_reads_stripped(&mock, objects_v2::NAME).await.len(),
                1,
                "{version:?} {at_checkpoint:?}"
            );
        }

        mock_server.abort();
    }

    /// With version 5 written in checkpoint 10 and version 8 in checkpoint 20, `max_version` 8 at
    /// checkpoint 15 selects version 8 once the served height reaches checkpoint 20, and then
    /// fails because version 8 was written after checkpoint 15. Below that served height, version
    /// 8 does not count even with its row already in the tables, and version 5 answers.
    #[tokio::test]
    async fn test_max_version_at_checkpoint_counts_versions_up_to_the_served_height() {
        for served in [15, 19, 20, 25] {
            let mock = MockBigtableServer::new();
            let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
            let kv_rpc =
                start_kv_rpc_at_heights(addr, StagesConfig::default(), OBJECTS_V2, |_| served)
                    .await;
            let id = ObjectID::random();
            insert_history(
                &mock,
                id,
                &[(10, 5, ObjectStatus::Live), (20, 8, ObjectStatus::Live)],
            )
            .await;

            let mut cases = vec![
                (
                    selector_request(id, None, Some(8), Some(15)),
                    if served < 20 {
                        Ok(5)
                    } else {
                        Err(tonic::Code::NotFound)
                    },
                ),
                (selector_request(id, None, Some(7), Some(15)), Ok(5)),
                (
                    selector_request(id, None, Some(8), Some(9)),
                    Err(tonic::Code::NotFound),
                ),
            ];
            if served >= 20 {
                cases.push((selector_request(id, None, Some(8), Some(20)), Ok(8)));
                cases.push((selector_request(id, None, Some(8), Some(served)), Ok(8)));
            }
            for (req, expected) in &cases {
                let outcome =
                    single_outcome(get_object(&kv_rpc, kv_rpc.admitted_request(req.clone())).await);
                assert_eq!(
                    &outcome, expected,
                    "GetObject, served height {served}: {req:?}"
                );
            }
            let mut batch = BatchGetObjectsRequest::default();
            batch.requests = cases.iter().map(|(req, _)| req.clone()).collect();
            let items = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
                .await
                .unwrap()
                .objects;
            for (item, (req, expected)) in items.iter().zip_debug_eq(&cases) {
                assert_eq!(
                    &batch_outcome(item),
                    expected,
                    "BatchGetObjects, served height {served}: {req:?}"
                );
            }
            mock_server.abort();
        }
    }

    /// A `max_version` read without `at_checkpoint` is bounded by the served height (10 here): a
    /// version written above it never answers, even when its row is already in the tables.
    #[tokio::test]
    async fn test_max_version_without_checkpoint_is_bounded_by_the_served_height() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");

        // `mutated` is live at version 3 from checkpoint 5 and at version 5 from checkpoint 12;
        // `created` is created at version 2 in checkpoint 12.
        let mutated = ObjectID::random();
        insert_history(
            &mock,
            mutated,
            &[(5, 3, ObjectStatus::Live), (12, 5, ObjectStatus::Live)],
        )
        .await;
        let created = ObjectID::random();
        insert_history(&mock, created, &[(12, 2, ObjectStatus::Live)]).await;
        let cases = [
            (selector_request(mutated, None, Some(8), None), Ok(3)),
            (
                selector_request(created, None, Some(8), None),
                Err(tonic::Code::NotFound),
            ),
        ];

        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), OBJECTS_V2).await;
        for paths in [
            &["object_id", "version"][..],
            &["object_id", "version", "digest"],
        ] {
            for (req, expected) in &cases {
                let mut req = req.clone();
                req.read_mask = Some(mask(paths));
                let request = kv_rpc.admitted_request(req.clone());
                let outcome = single_outcome(get_object(&kv_rpc, request).await);
                assert_eq!(&outcome, expected, "GetObject {req:?}");
            }

            let mut batch = BatchGetObjectsRequest::default();
            batch.requests = cases.iter().map(|(req, _)| req.clone()).collect();
            batch.read_mask = Some(mask(paths));
            let items = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
                .await
                .unwrap()
                .objects;
            for (item, (req, expected)) in items.iter().zip_debug_eq(&cases) {
                assert_eq!(
                    &batch_outcome(item),
                    expected,
                    "BatchGetObjects {req:?} {paths:?}"
                );
            }
        }

        mock_server.abort();
    }

    /// On an instance with `objects_v2`, latest and exact-version reads are bounded by the served
    /// height, with and without object contents, single and batched: a version written above it
    /// does not answer a latest read, which answers the version before it, and an exact read of
    /// it is `NOT_FOUND`, until the served height reaches it. A deletion at or below the served
    /// height answers a latest read `NOT_FOUND`. Without `objects_v2`, they read the newest rows
    /// of `objects`, whatever the served height.
    #[tokio::test]
    async fn test_latest_and_exact_reads_are_bounded_by_the_served_height() {
        for alpha_features in [OBJECTS_V2, AlphaFeatures::default()] {
            let bounded = alpha_features.objects_v2;
            for served in [15, 19, 20, 25] {
                let mock = MockBigtableServer::new();
                let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
                let kv_rpc =
                    start_kv_rpc_at_heights(addr, StagesConfig::default(), alpha_features, |_| {
                        served
                    })
                    .await;
                // `mutated` is live at version 5 from checkpoint 10 and at version 8 from
                // checkpoint 20; `deleted` is live at version 5 from checkpoint 10 and deleted
                // at version 6 in checkpoint 20; `created` is created at version 2 in
                // checkpoint 20.
                let mutated = ObjectID::random();
                insert_history(
                    &mock,
                    mutated,
                    &[(10, 5, ObjectStatus::Live), (20, 8, ObjectStatus::Live)],
                )
                .await;
                let deleted = ObjectID::random();
                insert_history(
                    &mock,
                    deleted,
                    &[(10, 5, ObjectStatus::Live), (20, 6, ObjectStatus::Deleted)],
                )
                .await;
                let created = ObjectID::random();
                insert_history(&mock, created, &[(20, 2, ObjectStatus::Live)]).await;

                let reached = !bounded || served >= 20;
                let not_found = Err(tonic::Code::NotFound);
                let mut cases = vec![
                    (
                        selector_request(mutated, None, None, None),
                        if reached { Ok(8) } else { Ok(5) },
                    ),
                    (
                        selector_request(mutated, Some(8), None, None),
                        if reached { Ok(8) } else { not_found },
                    ),
                    (selector_request(mutated, Some(5), None, None), Ok(5)),
                    (
                        selector_request(deleted, None, None, None),
                        if reached { not_found } else { Ok(5) },
                    ),
                    (selector_request(deleted, Some(6), None, None), not_found),
                    (selector_request(deleted, Some(5), None, None), Ok(5)),
                    (
                        selector_request(created, None, None, None),
                        if reached { Ok(2) } else { not_found },
                    ),
                    (
                        selector_request(created, Some(2), None, None),
                        if reached { Ok(2) } else { not_found },
                    ),
                ];
                // An exact read bounded by an `at_checkpoint` of its own keeps that bound,
                // below the served height too: the served height never loosens it.
                if alpha_features.objects_v2 {
                    cases.push((
                        selector_request(mutated, Some(8), None, Some(15)),
                        not_found,
                    ));
                }

                for paths in [
                    &["object_id", "version"][..],
                    &["object_id", "version", "digest"],
                ] {
                    let context = format!("{alpha_features:?}, served {served}, {paths:?}");
                    for (req, expected) in &cases {
                        let mut req = req.clone();
                        req.read_mask = Some(mask(paths));
                        let request = kv_rpc.admitted_request(req.clone());
                        let outcome = single_outcome(get_object(&kv_rpc, request).await);
                        assert_eq!(&outcome, expected, "GetObject {context}: {req:?}");
                    }

                    let mut batch = BatchGetObjectsRequest::default();
                    batch.requests = cases.iter().map(|(req, _)| req.clone()).collect();
                    batch.read_mask = Some(mask(paths));
                    let items = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
                        .await
                        .unwrap()
                        .objects;
                    for (item, (req, expected)) in items.iter().zip_debug_eq(&cases) {
                        assert_eq!(
                            &batch_outcome(item),
                            expected,
                            "BatchGetObjects {context}: {req:?}"
                        );
                    }
                }
                mock_server.abort();
            }
        }
    }

    /// On an instance with `objects_v2`, a latest or exact-version read admitted before the
    /// replica has a served height is `Unavailable` / `NOT_READY` (`starting`), single or
    /// batched, because its bound is unknown. Without `objects_v2`, the same reads need no height
    /// and answer the newest rows of `objects`.
    #[tokio::test]
    async fn test_reads_without_a_served_height() {
        use sui_rpc::proto::google::rpc::ErrorInfo;

        /// The code of a failed request, and the reason and `cause` of its one `ErrorInfo`.
        fn refusal(error: RpcError) -> (tonic::Code, String, Option<String>) {
            let status = error.into_status_proto();
            let error_infos: Vec<ErrorInfo> = status
                .details
                .iter()
                .filter_map(|detail| detail.to_msg::<ErrorInfo>().ok())
                .collect();
            let [info] = error_infos.as_slice() else {
                panic!("expected exactly one ErrorInfo in {status:?}");
            };
            (
                tonic::Code::from(status.code),
                info.reason.clone(),
                info.metadata.get("cause").cloned(),
            )
        }

        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let id = ObjectID::random();
        insert_history(&mock, id, &[(2, 2, ObjectStatus::Live)]).await;
        let starting = (
            tonic::Code::Unavailable,
            "NOT_READY".to_owned(),
            Some("starting".to_owned()),
        );

        for alpha_features in [OBJECTS_V2, AlphaFeatures::default()] {
            let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), alpha_features).await;
            let cases = [
                selector_request(id, None, None, None),
                selector_request(id, Some(2), None, None),
            ];
            let mut batch = BatchGetObjectsRequest::default();
            batch.requests = cases.to_vec();
            kv_rpc.cache.send_replace(None);
            let singles: Vec<_> = cases
                .iter()
                .map(|req| kv_rpc.admitted_request(req.clone()))
                .collect();
            let batch = kv_rpc.admitted_request(batch);

            for request in singles {
                let context = format!("{alpha_features:?}: {:?}", request.get_ref());
                let outcome = get_object(&kv_rpc, request).await;
                if alpha_features.objects_v2 {
                    assert_eq!(
                        refusal(outcome.unwrap_err()),
                        starting,
                        "GetObject {context}"
                    );
                } else {
                    assert_eq!(single_outcome(outcome), Ok(2), "GetObject {context}");
                }
            }

            let outcome = batch_get_objects(&kv_rpc, batch).await;
            if alpha_features.objects_v2 {
                assert_eq!(
                    refusal(outcome.unwrap_err()),
                    starting,
                    "BatchGetObjects {alpha_features:?}"
                );
            } else {
                let items = outcome.unwrap().objects;
                let versions: Vec<_> = items.iter().map(batch_outcome).collect();
                assert_eq!(
                    versions,
                    [Ok(2), Ok(2)],
                    "BatchGetObjects {alpha_features:?}"
                );
            }
        }

        mock_server.abort();
    }

    /// The BigTable reads, by table, of every lookup kind, for one `GetObject` and for a
    /// `BatchGetObjects` of the same lookup over three objects. Each object changed at checkpoints
    /// 1, 3, 5, 7 and 10, the served height. Reads for one lookup, then three:
    /// - latest: 1 `objects_v2` scan; 3.
    /// - `version`: 1 `objects_v2` multi-get; 1.
    /// - `version` with `at_checkpoint`: 1 `objects_v2` multi-get; 1.
    /// - `max_version`: 1 `objects_v2` scan; 3.
    /// - `max_version` with `at_checkpoint`: 1 `objects_v2` scan; 3.
    /// - `at_checkpoint`: 1 version index scan, then 1 `objects_v2` multi-get; 3 index scans and
    ///   1 multi-get.
    ///
    /// Latest and `version` reads are bounded by the served height at no extra read.
    ///
    /// No lookup reads the `objects` table.
    #[tokio::test]
    async fn test_reads_per_lookup() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), OBJECTS_V2).await;
        let ids = [0, 1, 2].map(|_| ObjectID::random());
        for id in ids {
            insert_history(
                &mock,
                id,
                &[
                    (1, 2, ObjectStatus::Live),
                    (3, 4, ObjectStatus::Live),
                    (5, 6, ObjectStatus::Live),
                    (7, 8, ObjectStatus::Live),
                    (10, 9, ObjectStatus::Live),
                ],
            )
            .await;
        }
        let index = object_versions_by_checkpoint::NAME;
        let rows = objects_v2::NAME;
        // (version, max_version, at_checkpoint), the version it answers, and the reads of one
        // lookup and of three, by table.
        type Reads<'a> = &'a [(&'static str, usize)];
        type Selector = (Option<u64>, Option<u64>, Option<u64>);
        let cases: [(Selector, u64, [Reads<'_>; 2]); 6] = [
            ((None, None, None), 9, [&[(rows, 1)], &[(rows, 3)]]),
            ((Some(4), None, None), 4, [&[(rows, 1)], &[(rows, 1)]]),
            ((Some(4), None, Some(5)), 4, [&[(rows, 1)], &[(rows, 1)]]),
            ((None, Some(6), None), 6, [&[(rows, 1)], &[(rows, 3)]]),
            ((None, Some(5), Some(5)), 4, [&[(rows, 1)], &[(rows, 3)]]),
            (
                (None, None, Some(5)),
                6,
                [&[(index, 1), (rows, 1)], &[(index, 3), (rows, 1)]],
            ),
        ];
        // The reads of the object tables since the last clear, by table.
        let reads = async || {
            let mut by_table = std::collections::BTreeMap::new();
            for call in mock.read_rows_calls().await {
                if [index, objects::NAME, rows].contains(&call.table.as_str()) {
                    *by_table.entry(call.table).or_insert(0) += 1;
                }
            }
            mock.clear_read_rows_calls().await;
            by_table
        };
        let expected_reads = |reads: Reads<'_>| {
            reads
                .iter()
                .map(|(table, count)| (table.to_string(), *count))
                .collect()
        };

        for ((version, max_version, at_checkpoint), answer, [single, batched]) in &cases {
            let context = format!("{version:?} {max_version:?} {at_checkpoint:?}");
            let request = |id| selector_request(id, *version, *max_version, *at_checkpoint);
            reads().await;
            let outcome =
                single_outcome(get_object(&kv_rpc, kv_rpc.admitted_request(request(ids[0]))).await);
            assert_eq!(outcome, Ok(*answer), "GetObject {context}");
            assert_eq!(reads().await, expected_reads(single), "GetObject {context}");

            let mut batch = BatchGetObjectsRequest::default();
            batch.requests = ids.map(request).to_vec();
            let items = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
                .await
                .unwrap()
                .objects;
            for item in &items {
                assert_eq!(
                    batch_outcome(item),
                    Ok(*answer),
                    "BatchGetObjects {context}"
                );
            }
            assert_eq!(
                reads().await,
                expected_reads(batched),
                "BatchGetObjects {context}"
            );
        }

        mock_server.abort();
    }

    /// `max_version` reads, `version` reads bounded by `at_checkpoint`, and `at_checkpoint` reads
    /// alone are `Unimplemented` with exactly one `ErrorInfo`, `NOT_SERVED_HERE` /
    /// `disabled_by_config`, unless `objects_v2` is enabled. Refusals come first, even when
    /// `at_checkpoint` is above the served height. A batch with an item the instance cannot serve
    /// fails as a whole.
    #[tokio::test]
    async fn test_max_version_and_checkpoint_bounds_need_the_flag() {
        use sui_rpc::proto::google::rpc::ErrorInfo;
        use sui_rpc::proto::sui::rpc::v2::ErrorReason;

        /// The code of a failed request, and the `cause` of its `NOT_SERVED_HERE` refusal. A
        /// refusal carries exactly one `ErrorInfo`, whose only metadata is its `cause`.
        fn refusal(error: RpcError) -> (tonic::Code, Option<String>) {
            let status = error.into_status_proto();
            let error_infos: Vec<ErrorInfo> = status
                .details
                .iter()
                .filter_map(|detail| detail.to_msg::<ErrorInfo>().ok())
                .collect();
            let code = tonic::Code::from(status.code);
            if code != tonic::Code::Unimplemented {
                return (code, None);
            }
            let [info] = error_infos.as_slice() else {
                panic!("expected exactly one ErrorInfo in {status:?}");
            };
            assert_eq!(info.domain, ErrorReason::DOMAIN, "{status:?}");
            assert_eq!(
                info.reason,
                ErrorReason::NotServedHere.as_str_name(),
                "{status:?}"
            );
            assert_eq!(info.metadata.len(), 1, "{status:?}");
            (code, info.metadata.get("cause").cloned())
        }

        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let id = ObjectID::random();
        insert_history(&mock, id, &[(2, 2, ObjectStatus::Live)]).await;

        let disabled = Err((
            tonic::Code::Unimplemented,
            Some("disabled_by_config".to_owned()),
        ));
        for alpha_features in [AlphaFeatures::default(), OBJECTS_V2] {
            let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), alpha_features).await;
            // The served height is 10.
            for (version, max_version, at_checkpoint, when_enabled) in [
                (Some(2), None, Some(5), Ok(2)),
                (None, Some(2), None, Ok(2)),
                (None, Some(2), Some(5), Ok(2)),
                (None, None, Some(5), Ok(2)),
                (
                    Some(2),
                    None,
                    Some(11),
                    Err((tonic::Code::OutOfRange, None)),
                ),
                (
                    None,
                    Some(2),
                    Some(11),
                    Err((tonic::Code::OutOfRange, None)),
                ),
                (None, None, Some(11), Err((tonic::Code::OutOfRange, None))),
            ] {
                let enabled = alpha_features.objects_v2;
                let expected = if enabled {
                    when_enabled
                } else {
                    disabled.clone()
                };
                let context =
                    format!("enabled {enabled}: {version:?} {max_version:?} {at_checkpoint:?}");
                let req = selector_request(id, version, max_version, at_checkpoint);
                let request = kv_rpc.admitted_request(req.clone());
                let outcome = get_object(&kv_rpc, request)
                    .await
                    .map(|response| response.object.unwrap().version.unwrap())
                    .map_err(refusal);
                assert_eq!(outcome, expected, "GetObject {context}");

                let mut batch = BatchGetObjectsRequest::default();
                batch.requests = vec![selector_request(id, None, None, None), req];
                let outcome = match batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch)).await
                {
                    Ok(response) => {
                        batch_outcome(&response.objects[1]).map_err(|code| (code, None))
                    }
                    Err(err) => Err(refusal(err)),
                };
                assert_eq!(outcome, expected, "BatchGetObjects {context}");
            }
        }

        mock_server.abort();
    }

    /// With `objects_v2`, the watermarks of both the version index and `objects_v2` bound the
    /// served height; without it, neither does.
    #[tokio::test]
    async fn test_object_indexes_bound_the_served_height() {
        for lagging in [
            sui_kvstore::OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE,
            sui_kvstore::OBJECTS_V2_PIPELINE,
        ] {
            for (alpha_features, served) in [(AlphaFeatures::default(), 10), (OBJECTS_V2, 7)] {
                let enabled = alpha_features.objects_v2;
                let mock = MockBigtableServer::new();
                let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
                let kv_rpc = start_kv_rpc_at_heights(
                    addr,
                    StagesConfig::default(),
                    alpha_features,
                    |pipeline| {
                        if pipeline == lagging { 7 } else { 10 }
                    },
                )
                .await;
                assert_eq!(
                    ServedHeight::of(&kv_rpc.admitted_request(()))
                        .unwrap()
                        .checkpoint,
                    served,
                    "{lagging} lagging, enabled {enabled}",
                );
                mock_server.abort();
            }
        }
    }

    /// On an instance without `objects_v2`, a batch of exact versions goes out as `objects`
    /// multi-gets of at most the stage's `max-seeks-per-read` keys, and every item is answered,
    /// whether its version is stored or not.
    #[tokio::test]
    async fn test_batch_exact_versions_split_into_objects_stage_reads() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let stages = StagesConfig {
            objects: Some(StageConfig {
                max_seeks_per_read: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        };
        let kv_rpc = start_kv_rpc(addr, stages, AlphaFeatures::default()).await;

        // Versions 1 to 5 are requested; only the odd ones are stored.
        let id = ObjectID::random();
        let mut stored = HashMap::new();
        for version in [1, 3, 5] {
            let object = Object::with_id_owner_version_for_testing(
                id,
                SequenceNumber::from_u64(version),
                Owner::AddressOwner(SuiAddress::ZERO),
            );
            mock.insert_row(
                objects::NAME,
                objects::encode_key(&ObjectKey(id, object.version())),
                objects::encode(&object).unwrap(),
            )
            .await;
            stored.insert(version, object);
        }
        let mut batch = BatchGetObjectsRequest::default();
        batch.requests = (1..=5)
            .map(|version| {
                let mut req = GetObjectRequest::default();
                req.object_id = Some(id.to_canonical_string(true));
                req.version = Some(version);
                req
            })
            .collect();
        batch.read_mask = Some(mask(&["version", "digest"]));

        mock.clear_read_rows_calls().await;
        let response = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
            .await
            .unwrap();

        assert_eq!(response.objects.len(), 5);
        for (index, item) in response.objects.iter().enumerate() {
            let version = index as u64 + 1;
            match stored.get(&version) {
                Some(object) => {
                    assert_eq!(item.object().version, Some(version), "{item:?}");
                    assert_eq!(
                        item.object().digest,
                        Some(object.digest().to_string()),
                        "{item:?}"
                    );
                }
                None => assert_eq!(item.error().code, tonic::Code::NotFound as i32, "{item:?}"),
            }
        }

        let reads: Vec<_> = mock
            .read_rows_calls()
            .await
            .into_iter()
            .filter(|call| call.table == objects::NAME)
            .map(|call| call.row_keys)
            .collect();
        assert_eq!(
            reads.len(),
            3,
            "five keys in reads of at most two: {reads:?}"
        );
        assert!(reads.iter().all(|keys| keys.len() <= 2), "{reads:?}");
        let mut read_keys: Vec<_> = reads.into_iter().flatten().collect();
        read_keys.sort();
        let requested_keys: Vec<_> = (1..=5)
            .map(|version| objects::encode_key(&ObjectKey(id, SequenceNumber::from_u64(version))))
            .collect();
        assert_eq!(read_keys, requested_keys, "each key is read exactly once");

        mock_server.abort();
    }

    /// A lookup's `objects_v2` row is read as soon as its own scan ends, without waiting for the
    /// rest of its scan group: when one group's `at_checkpoint` scans end one at a time, their
    /// rows go out in more than one `objects_v2` read, each row once, and every request is
    /// answered.
    #[tokio::test]
    async fn test_batch_scan_answers_reach_objects_reads_as_each_scan_ends() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        // One group of four scans.
        let stages = StagesConfig {
            objects: Some(StageConfig {
                max_seeks_per_read: Some(4),
                ..Default::default()
            }),
            ..Default::default()
        };
        // One permit per request, and 25ms per row read, so the scans end 25ms apart.
        let kv_rpc = start_kv_rpc_with_request_concurrency(addr, stages, OBJECTS_V2, 1).await;
        mock.set_read_rows_latency(Duration::from_millis(25)).await;

        // Four objects, each live at version 1 from checkpoint 1.
        let stored: Vec<Object> = (0..4)
            .map(|_| {
                Object::with_id_owner_version_for_testing(
                    ObjectID::random(),
                    SequenceNumber::from_u64(1),
                    Owner::AddressOwner(SuiAddress::ZERO),
                )
            })
            .collect();
        for object in &stored {
            insert_history(&mock, object.id(), &[(1, 1, ObjectStatus::Live)]).await;
        }
        let mut batch = BatchGetObjectsRequest::default();
        batch.requests = stored
            .iter()
            .map(|object| {
                let mut req = GetObjectRequest::default();
                req.object_id = Some(object.id().to_canonical_string(true));
                req.at_checkpoint = Some(5);
                req
            })
            .collect();
        batch.read_mask = Some(mask(&["object_id", "version", "digest"]));

        mock.clear_read_rows_calls().await;
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch)),
        )
        .await
        .expect("the batch stalled")
        .unwrap();
        assert_eq!(response.objects.len(), stored.len());
        for (item, object) in response.objects.iter().zip_debug_eq(&stored) {
            assert_eq!(
                item.object().object_id,
                Some(object.id().to_canonical_string(true)),
                "{item:?}"
            );
            assert_eq!(
                item.object().digest,
                Some(object.digest().to_string()),
                "{item:?}"
            );
        }

        let reads: Vec<_> = mock
            .read_rows_calls()
            .await
            .into_iter()
            .filter(|call| call.table == objects_v2::NAME)
            .map(|call| call.row_keys)
            .collect();
        assert!(
            reads.len() > 1,
            "the group's rows waited for its slowest scan: {reads:?}"
        );
        let mut read_keys: Vec<_> = reads.into_iter().flatten().collect();
        read_keys.sort();
        let mut stored_keys: Vec<_> = stored
            .iter()
            .map(|object| objects_v2::encode_key(&ObjectKey(object.id(), object.version())))
            .collect();
        stored_keys.sort();
        assert_eq!(read_keys, stored_keys, "each row is read exactly once");

        mock_server.abort();
    }

    /// Every request of a batch gets its own lookup's answer, in request order, including a
    /// request that repeats an earlier one, and a lookup with `at_checkpoint` above the served
    /// height fails alone, without a read. Each `objects_v2` row is read once: an exact version
    /// and the lookups at checkpoint 7 that resolve to it share one multi-get. Only the
    /// `at_checkpoint` lookup at checkpoint 7 reads the version index.
    #[tokio::test]
    async fn test_batch_answers_each_request_and_reads_each_row_once() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");

        // `pinned` is live at version 3 from checkpoint 5; `latest` has one version, 1.
        let pinned = Object::with_id_owner_version_for_testing(
            ObjectID::random(),
            SequenceNumber::from_u64(3),
            Owner::AddressOwner(SuiAddress::ZERO),
        );
        let latest = Object::with_id_owner_version_for_testing(
            ObjectID::random(),
            SequenceNumber::from_u64(1),
            Owner::AddressOwner(SuiAddress::ZERO),
        );
        insert_history(&mock, pinned.id(), &[(5, 3, ObjectStatus::Live)]).await;
        insert_history(&mock, latest.id(), &[(1, 1, ObjectStatus::Live)]).await;

        let request = |object: &Object,
                       version: Option<u64>,
                       max_version: Option<u64>,
                       at_checkpoint: Option<u64>| {
            selector_request(object.id(), version, max_version, at_checkpoint)
        };
        let mut batch = BatchGetObjectsRequest::default();
        batch.requests = vec![
            request(&pinned, Some(3), None, None),
            request(&latest, None, None, None),
            request(&pinned, None, None, Some(7)),
            request(&pinned, Some(3), None, None),
            request(&pinned, Some(4), None, None),
            request(&latest, None, None, None),
            request(&pinned, None, None, Some(11)),
            request(&pinned, Some(3), None, Some(7)),
            request(&pinned, None, Some(3), Some(7)),
            request(&pinned, Some(3), None, Some(11)),
            request(&pinned, None, Some(3), Some(11)),
        ];
        batch.read_mask = Some(mask(&["object_id", "version", "digest"]));
        let found = |object: &Object| -> Result<_, i32> {
            Ok((
                Some(object.id().to_canonical_string(true)),
                Some(object.version().value()),
                Some(object.digest().to_string()),
            ))
        };
        let out_of_range = Err(tonic::Code::OutOfRange as i32);
        let expected = vec![
            found(&pinned),
            found(&latest),
            found(&pinned),
            found(&pinned),
            Err(tonic::Code::NotFound as i32),
            found(&latest),
            out_of_range.clone(),
            found(&pinned),
            found(&pinned),
            out_of_range.clone(),
            out_of_range,
        ];
        let pinned_row_key = objects_v2::encode_key(&ObjectKey(pinned.id(), pinned.version()));

        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), OBJECTS_V2).await;
        mock.clear_read_rows_calls().await;
        let answers: Vec<_> = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch))
            .await
            .unwrap()
            .objects
            .into_iter()
            .map(|item| match item.result {
                Some(get_object_result::Result::Object(object)) => {
                    Ok((object.object_id, object.version, object.digest))
                }
                Some(get_object_result::Result::Error(status)) => Err(status.code),
                other => panic!("unexpected result: {other:?}"),
            })
            .collect();
        assert_eq!(answers, expected);

        // The `max_version` lookup's scan of `objects_v2` returns the row too, but it is no
        // multi-get.
        let calls = mock.read_rows_calls().await;
        let pinned_reads = calls
            .iter()
            .filter(|call| call.table == objects_v2::NAME && call.row_ranges.is_empty())
            .flat_map(|call| &call.row_keys)
            .filter(|key| **key == pinned_row_key)
            .count();
        assert_eq!(
            pinned_reads, 1,
            "lookups share one multi-get of the row: {calls:?}"
        );
        let index_scans = calls
            .iter()
            .filter(|call| call.table == object_versions_by_checkpoint::NAME)
            .count();
        assert_eq!(index_scans, 1, "{calls:?}");

        mock_server.abort();
    }

    /// A batch completes on a single permit with more scan groups than the `objects` stage runs
    /// at once, its lookups split between scans and plain version reads: a scan that holds the
    /// permit runs to its end and returns it, whether or not the `objects` reads it feeds are
    /// taking lookups. Every request gets its own lookup's answer, found or `NOT_FOUND`.
    #[tokio::test]
    async fn test_batch_scans_do_not_starve_object_reads_of_permits() {
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        // One permit per request, scan groups of two, and one group and one `objects` read of
        // two keys at a time.
        let stages = StagesConfig {
            objects: Some(StageConfig {
                max_seeks_per_read: Some(2),
                concurrency: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        };
        let kv_rpc = start_kv_rpc_with_request_concurrency(addr, stages, OBJECTS_V2, 1).await;

        // Eight objects. The even ones are live at version 1 from checkpoint 1 and at version 2
        // from checkpoint 7; the odd ones only at version 1, from checkpoint 7. One object's
        // lookups have different answers, so an answer that reaches another lookup's request
        // fails the test.
        let ids: Vec<ObjectID> = (0..8).map(|_| ObjectID::random()).collect();
        for (index, &id) in ids.iter().enumerate() {
            let history: &[(u64, u64, ObjectStatus)] = if index % 2 == 0 {
                &[(1, 1, ObjectStatus::Live), (7, 2, ObjectStatus::Live)]
            } else {
                &[(7, 1, ObjectStatus::Live)]
            };
            insert_history(&mock, id, history).await;
        }

        // Each object at version 1, latest, at checkpoint 5, and at the missing version 3: 16
        // scans in eight groups, and 16 plain version reads.
        let cases: Vec<(ObjectID, GetObjectRequest, Result<u64, tonic::Code>)> = ids
            .iter()
            .enumerate()
            .flat_map(|(index, &id)| {
                let (latest, at_checkpoint_5) = if index % 2 == 0 {
                    (Ok(2), Ok(1))
                } else {
                    (Ok(1), Err(tonic::Code::NotFound))
                };
                [
                    (selector_request(id, Some(1), None, None), Ok(1)),
                    (selector_request(id, None, None, None), latest),
                    (selector_request(id, None, None, Some(5)), at_checkpoint_5),
                    (
                        selector_request(id, Some(3), None, None),
                        Err(tonic::Code::NotFound),
                    ),
                ]
                .map(|(req, expected)| (id, req, expected))
            })
            .collect();
        let mut batch = BatchGetObjectsRequest::default();
        batch.requests = cases.iter().map(|(_, req, _)| req.clone()).collect();
        batch.read_mask = Some(mask(&["object_id", "version", "digest"]));

        let response = tokio::time::timeout(
            Duration::from_secs(10),
            batch_get_objects(&kv_rpc, kv_rpc.admitted_request(batch)),
        )
        .await
        .expect("the batch stalled on its own limiter")
        .unwrap();
        assert_eq!(response.objects.len(), cases.len());
        for (item, (id, req, expected)) in response.objects.iter().zip_debug_eq(&cases) {
            assert_eq!(batch_outcome(item), *expected, "{req:?}: {item:?}");
            if expected.is_ok() {
                assert_eq!(
                    item.object().object_id,
                    Some(id.to_canonical_string(true)),
                    "{req:?}: {item:?}"
                );
            }
        }

        mock_server.abort();
    }

    #[tokio::test]
    async fn test_batch_get_objects_limit_exceeded() {
        let mock = MockBigtableServer::new();
        let (addr, server) = mock.start().await.expect("start mock BigTable");
        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), AlphaFeatures::default()).await;

        let requests = (0..MAX_BATCH_REQUESTS + 1)
            .map(|_| {
                let mut req = GetObjectRequest::default();
                req.object_id = Some(ObjectID::random().to_canonical_string(true));
                req.version = Some(1);
                req
            })
            .collect();

        let mut req = BatchGetObjectsRequest::default();
        req.requests = requests;

        let err = batch_get_objects(&kv_rpc, kv_rpc.admitted_request(req))
            .await
            .unwrap_err();
        let status: tonic::Status = err.into();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);

        server.abort();
    }
}
