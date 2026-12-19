// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::ops::Bound;
use std::sync::Arc;

use crate::Result;
use crate::RpcError;
use crate::RpcService;
use crate::grpc::v2::ledger_service::ListingStream;
use crate::grpc::v2::ledger_service::chunked_scan::ChunkArgs;
use crate::grpc::v2::ledger_service::chunked_scan::ChunkedScan;
use crate::grpc::v2::ledger_service::chunked_scan::ScanChunkDone;
use crate::grpc::v2::ledger_service::chunked_scan::cancelled;
use crate::grpc::v2::ledger_service::chunked_scan::spawn_list_chunk;
use crate::grpc::v2::render::RenderContext;
use crate::reader::indexes_disabled;
use futures::StreamExt;
use prost_types::FieldMask;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::proto::google::rpc::bad_request::FieldViolation;
use sui_rpc::proto::sui::rpc::v2::ErrorReason;
use sui_rpc::proto::sui::rpc::v2::ListObjectsRequest;
use sui_rpc::proto::sui::rpc::v2::ListObjectsResponse;
use sui_rpc::proto::sui::rpc::v2::Object;
use sui_rpc::proto::sui::rpc::v2::QueryEnd;
use sui_rpc::proto::sui::rpc::v2::QueryEndReason;
use sui_rpc::proto::sui::rpc::v2::QueryOptions;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SequenceNumber;
use sui_types::storage::ObjectByTypeInfo;
use sui_types::storage::ObjectByTypeKey;
use sui_types::storage::OwnedObjectFilter;
use sui_types::storage::OwnedObjectKey;
use sui_types::storage::OwnedObjectOwner;
use sui_types::storage::RpcStateReader;

use super::checkpoint::PinSource;
use super::checkpoint::PinnedStateRead;
use super::checkpoint::resolve_pinned;
use super::cursor::StateCursor;
use super::cursor::StateCursorKey;
use super::cursor::parse_query_options;
use super::cursor::wrong_cursor_scope;
use super::filter::owned_object_filter;
use super::list_owned_objects::owned_object_to_proto;
use super::list_owned_objects::parse_owner;
use super::list_owned_objects::should_load_object;

const DEFAULT_PAGE_SIZE: usize = 50;
const MAX_PAGE_SIZE: usize = 1000;
const CHUNK_SIZE: usize = 64;
const READ_MASK_DEFAULT: &str = crate::read_mask_defaults::OWNED_OBJECT;

/// Lists objects from one index snapshot, pinned before the stream is returned. The snapshot's
/// checkpoint is the listing's height.
#[tracing::instrument(skip(service))]
pub(super) async fn list_objects(
    service: RpcService,
    request: ListObjectsRequest,
) -> Result<ListingStream<ListObjectsResponse>> {
    service
        .reader
        .inner()
        .indexes()
        .ok_or_else(indexes_disabled)?;
    let owner = match (request.owner_kind, request.owner.as_deref()) {
        (None, None) => None,
        (owner_kind, owner) => Some(parse_owner(owner_kind, owner)?),
    };

    let filter = request
        .filter
        .as_ref()
        .map(owned_object_filter)
        .transpose()?
        .map(Arc::new);
    let read_mask = {
        let read_mask = request
            .read_mask
            .unwrap_or_else(|| FieldMask::from_str(READ_MASK_DEFAULT));
        read_mask.validate::<Object>().map_err(|path| {
            FieldViolation::new("read_mask")
                .with_description(format!("invalid read_mask path: {path}"))
                .with_reason(ErrorReason::FieldInvalid)
        })?;
        Arc::new(FieldMaskTree::from(read_mask))
    };

    let should_load = if owner.is_some() {
        should_load_object(&read_mask)
    } else {
        should_load_object_by_type(&read_mask)
    };

    let (pin, descending, limit, bounds, exhausted_end_reason) = match owner {
        None => {
            let (pin, descending, limit, lower, upper, exhausted_end_reason) = parse_list_options(
                request.options.as_ref(),
                request.at_checkpoint,
                |field, key| match key {
                    StateCursorKey::Objects { key } => Ok(key),
                    _ => Err(wrong_cursor_scope(
                        field,
                        "cursor does not match ListObjects",
                    )),
                },
            )?;
            (
                pin,
                descending,
                limit,
                ScanBounds::ByType { lower, upper },
                exhausted_end_reason,
            )
        }
        Some(owner) => {
            let (pin, descending, limit, lower, upper, exhausted_end_reason) = parse_list_options(
                request.options.as_ref(),
                request.at_checkpoint,
                |field, key| match key {
                    StateCursorKey::ObjectsByOwner {
                        owner: cur_owner,
                        key,
                    } if cur_owner == owner => Ok(key),
                    _ => Err(wrong_cursor_scope(
                        field,
                        "cursor does not match this ListObjects owner",
                    )),
                },
            )?;
            (
                pin,
                descending,
                limit,
                ScanBounds::ByOwner {
                    owner,
                    lower,
                    upper,
                },
                exhausted_end_reason,
            )
        }
    };
    let pinned = Arc::new(resolve_pinned(service.reader.inner().as_ref(), pin, true)?);
    let height = pinned.checkpoint;
    let initial_state = ObjectsScanState { pinned, bounds };
    let stream = async_stream::try_stream! {
        let mut scan = ChunkedScan::new(initial_state, limit, CHUNK_SIZE, 0, move |state, args| {
            let service = service.clone();
            let filter = filter.clone();
            let read_mask = read_mask.clone();
            spawn_list_chunk(None, move |_| {
                read_chunk(
                    &service,
                    state,
                    filter.as_deref(),
                    &read_mask,
                    should_load,
                    descending,
                    exhausted_end_reason,
                    args,
                )
            })
        });

        while let Some(frame) = scan.next_item().await? {
            yield frame;
        }
        let terminal = scan.into_terminal().expect("scan always sets terminal");
        if terminal != QueryEndReason::ItemLimit {
            yield ListObjectsResponse::default()
                .with_end(QueryEnd::default().with_reason(terminal));
        }
    };

    Ok(ListingStream {
        items: stream.boxed(),
        height,
    })
}

enum ScanBounds {
    ByType {
        lower: Bound<ObjectByTypeKey>,
        upper: Bound<ObjectByTypeKey>,
    },
    ByOwner {
        owner: OwnedObjectOwner,
        lower: Bound<OwnedObjectKey>,
        upper: Bound<OwnedObjectKey>,
    },
}

struct ObjectsScanState {
    pinned: Arc<PinnedStateRead>,
    bounds: ScanBounds,
}
type ObjectsChunkDone = ScanChunkDone<ObjectsScanState, ListObjectsResponse, QueryEndReason>;

#[allow(clippy::too_many_arguments)]
fn read_chunk(
    service: &RpcService,
    state: ObjectsScanState,
    filter: Option<&OwnedObjectFilter>,
    read_mask: &FieldMaskTree,
    should_load: bool,
    descending: bool,
    exhausted_end_reason: QueryEndReason,
    args: ChunkArgs,
) -> Result<ObjectsChunkDone> {
    if args.cancel.is_cancelled() {
        return Err(cancelled());
    }
    let reader = service.reader.inner();
    let ObjectsScanState { pinned, mut bounds } = state;

    let render_context = RenderContext::empty(&service.reader);
    let mut items = match &mut bounds {
        ScanBounds::ByType { lower, upper } => {
            let iter = pinned.indexes.objects_by_type_iter(
                filter,
                lower.clone(),
                upper.clone(),
                descending,
            )?;
            collect_chunk(iter, lower, upper, descending, &args, |info| {
                let object = render_object(
                    service,
                    reader.as_ref(),
                    &pinned,
                    &render_context,
                    read_mask,
                    should_load,
                    info.object_id,
                    info.version,
                    || object_by_type_to_proto(&info, read_mask),
                )?;
                let key = ObjectByTypeKey {
                    object_type: info.object_type,
                    object_id: info.object_id,
                };
                let cursor = StateCursor::encode_objects(pinned.checkpoint, &key);
                Ok((
                    ListObjectsResponse::default()
                        .with_object(object)
                        .with_cursor(cursor),
                    key,
                ))
            })?
        }
        ScanBounds::ByOwner {
            owner,
            lower,
            upper,
        } => {
            let iter = pinned.indexes.owned_objects_iter(
                *owner,
                filter,
                lower.clone(),
                upper.clone(),
                descending,
            )?;
            collect_chunk(iter, lower, upper, descending, &args, |info| {
                let object = render_object(
                    service,
                    reader.as_ref(),
                    &pinned,
                    &render_context,
                    read_mask,
                    should_load,
                    info.object_id,
                    info.version,
                    || owned_object_to_proto(&info, read_mask),
                )?;
                let key = OwnedObjectKey {
                    object_type: info.object_type,
                    balance: info.balance,
                    object_id: info.object_id,
                };
                let cursor = StateCursor::encode_objects_by_owner(pinned.checkpoint, *owner, &key);
                Ok((
                    ListObjectsResponse::default()
                        .with_object(object)
                        .with_cursor(cursor),
                    key,
                ))
            })?
        }
    };

    // Re-check the object pruning floor before releasing any frame from this chunk.
    pinned.check_object_floor(reader.as_ref())?;

    let produced = items.len();
    let (next_state, terminal) = if produced == args.remaining_request_item_limit {
        items
            .last_mut()
            .expect("remaining_request_item_limit >= 1")
            .end = Some(QueryEnd::default().with_reason(QueryEndReason::ItemLimit));
        (None, QueryEndReason::ItemLimit)
    } else if produced < args.chunk_item_limit {
        (None, exhausted_end_reason)
    } else {
        (
            Some(ObjectsScanState { pinned, bounds }),
            exhausted_end_reason,
        )
    };
    Ok(ScanChunkDone {
        items,
        produced,
        next_state,
        terminal,
        remaining_scan_budget: args.scan_budget,
    })
}

#[allow(clippy::type_complexity)]
fn parse_list_options<K>(
    options: Option<&QueryOptions>,
    at_checkpoint: Option<u64>,
    extract_key: impl Fn(&str, StateCursorKey) -> Result<K>,
) -> Result<(PinSource, bool, usize, Bound<K>, Bound<K>, QueryEndReason)> {
    let opts = parse_query_options(
        options,
        at_checkpoint,
        DEFAULT_PAGE_SIZE,
        MAX_PAGE_SIZE,
        extract_key,
    )?;
    let pin = opts.pin;
    let descending = opts.descending;
    let limit = opts.limit;
    let (lower, upper, exhausted_end_reason) = opts.into_bounds();
    Ok((pin, descending, limit, lower, upper, exhausted_end_reason))
}

fn collect_chunk<I, E: std::fmt::Display, K>(
    mut rows: impl Iterator<Item = std::result::Result<I, E>>,
    lower: &mut Bound<K>,
    upper: &mut Bound<K>,
    descending: bool,
    args: &ChunkArgs,
    mut make_frame: impl FnMut(I) -> Result<(ListObjectsResponse, K)>,
) -> Result<Vec<ListObjectsResponse>> {
    let mut items = Vec::with_capacity(args.chunk_item_limit);
    let mut last_key = None;
    while items.len() < args.chunk_item_limit {
        if args.cancel.is_cancelled() {
            return Err(cancelled());
        }
        let Some(info) = rows
            .next()
            .transpose()
            .map_err(|e| RpcError::new(tonic::Code::Internal, e.to_string()))?
        else {
            break;
        };
        let (frame, key) = make_frame(info)?;
        last_key = Some(key);
        items.push(frame);
    }
    if items.len() == args.chunk_item_limit && items.len() < args.remaining_request_item_limit {
        let resume_key = last_key.expect("non-empty chunk always records last_key");
        if descending {
            *upper = Bound::Excluded(resume_key);
        } else {
            *lower = Bound::Excluded(resume_key);
        }
    }
    Ok(items)
}
#[allow(clippy::too_many_arguments)]
fn render_object(
    service: &RpcService,
    reader: &dyn RpcStateReader,
    pinned: &PinnedStateRead,
    render_context: &RenderContext<'_>,
    read_mask: &FieldMaskTree,
    should_load: bool,
    object_id: ObjectID,
    version: SequenceNumber,
    from_index: impl FnOnce() -> Object,
) -> Result<Object> {
    if should_load {
        let Some(object) = reader.get_object_by_key(&object_id, version) else {
            return Err(pinned.missing_object_error(reader, object_id, version));
        };
        Ok(service.render_object_to_proto(&object, read_mask, render_context))
    } else {
        Ok(from_index())
    }
}

fn should_load_object_by_type(mask: &FieldMaskTree) -> bool {
    // `object_by_type` stores only `(object_type, object_id) -> version`, not coin balance.
    mask.contains(Object::BALANCE_FIELD) || should_load_object(mask)
}

fn object_by_type_to_proto(info: &ObjectByTypeInfo, mask: &FieldMaskTree) -> Object {
    let mut message = Object::default();

    if mask.contains(Object::OBJECT_ID_FIELD) {
        message.object_id = Some(info.object_id.to_canonical_string(true));
    }
    if mask.contains(Object::VERSION_FIELD) {
        message.version = Some(info.version.value());
    }
    if mask.contains(Object::OBJECT_TYPE_FIELD) {
        message.object_type = Some(info.object_type.to_canonical_string(true));
    }

    message
}

#[cfg(test)]
mod tests {
    use futures::TryStreamExt;
    use sui_rpc::proto::sui::rpc::v2::ObjectFilter;
    use sui_rpc::proto::sui::rpc::v2::ObjectLiteral;
    use sui_rpc::proto::sui::rpc::v2::ObjectTerm;
    use sui_rpc::proto::sui::rpc::v2::ObjectTypeFilter;
    use sui_rpc::proto::sui::rpc::v2::Ordering;
    use sui_rpc::proto::sui::rpc::v2::QueryOptions;
    use sui_rpc::proto::sui::rpc::v2::object_literal;
    use sui_types::base_types::SequenceNumber;
    use sui_types::object::Owner;
    use sui_types::storage::OwnedObjectKey;
    use sui_types::storage::OwnedObjectOwner;

    use super::*;
    use crate::grpc::v2::state_service::test_support::TestStateStore;
    use crate::grpc::v2::state_service::test_support::dummy_struct_bytes;
    use crate::grpc::v2::state_service::test_support::make_struct_object;
    use crate::grpc::v2::state_service::test_support::struct_tag;
    use crate::grpc::v2::state_service::test_support::test_address;
    use crate::grpc::v2::state_service::test_support::test_object_id;
    use crate::reader::assert_refusal;

    fn type_filter(object_type: &str, negated: bool) -> ObjectFilter {
        let mut tf = ObjectTypeFilter::default();
        tf.object_type = Some(object_type.to_owned());
        let mut lit = ObjectLiteral::default();
        lit.negated = negated;
        lit.predicate = Some(object_literal::Predicate::ObjectType(tf));
        let mut term = ObjectTerm::default();
        term.literals = vec![lit];
        let mut filter = ObjectFilter::default();
        filter.terms = vec![term];
        filter
    }

    async fn collect_frames(
        service: &RpcService,
        request: ListObjectsRequest,
    ) -> Result<Vec<ListObjectsResponse>> {
        let stream = list_objects(service.clone(), request).await?.items;
        stream.try_collect().await
    }

    /// A listing without `at_checkpoint` pins the newest snapshot before it returns its stream:
    /// its height is that snapshot's checkpoint, and it lists that snapshot even when a newer one
    /// is taken before the stream is read.
    #[tokio::test]
    async fn latest_listing_is_pinned_before_its_stream_is_read() {
        let (store, service) = TestStateStore::open(5);
        let object = |version, contents| {
            make_struct_object(
                test_object_id(1),
                version,
                Owner::AddressOwner(test_address(1)),
                struct_tag("0x1::a::A"),
                dummy_struct_bytes(test_object_id(1), contents),
            )
        };
        store.put_object(object(1, 1));
        store.take_snapshot(10);

        let mut request = ListObjectsRequest::default();
        request.read_mask = Some(FieldMask::from_str("object_id,version"));
        let listing = list_objects(service.clone(), request).await.unwrap();
        assert_eq!(listing.height, 10);

        store.replace_object(&object(1, 1), object(2, 99));
        store.take_snapshot(11);
        let frames: Vec<_> = listing.items.try_collect().await.unwrap();
        assert_eq!(frames[0].object.as_ref().unwrap().version(), 1);
    }

    #[tokio::test]
    async fn streams_unfiltered_filtered_reverse_and_exact_frame_invariants() {
        let (store, service) = TestStateStore::open(5);
        let alice = test_address(1);
        let o1 = make_struct_object(
            test_object_id(1),
            1,
            Owner::AddressOwner(alice),
            struct_tag("0x1::a::A"),
            dummy_struct_bytes(test_object_id(1), 1),
        );
        let o2 = make_struct_object(
            test_object_id(2),
            1,
            Owner::Shared {
                initial_shared_version: SequenceNumber::from_u64(1),
            },
            struct_tag("0x2::b::B"),
            dummy_struct_bytes(test_object_id(2), 2),
        );
        let o3 = make_struct_object(
            test_object_id(3),
            1,
            Owner::Immutable,
            struct_tag("0x3::c::C"),
            dummy_struct_bytes(test_object_id(3), 3),
        );
        store.put_object(o1.clone());
        store.put_object(o2);
        store.put_object(o3);
        store.take_snapshot(10);

        // Mutate o1 at checkpoint 11; checkpoint 10 stream must still see v1.
        let o1_v2 = make_struct_object(
            test_object_id(1),
            2,
            Owner::AddressOwner(alice),
            struct_tag("0x1::a::A"),
            dummy_struct_bytes(test_object_id(1), 99),
        );
        store.replace_object(&o1, o1_v2);
        store.take_snapshot(11);

        // Unfiltered ascending at checkpoint 10: 3 item frames + 1 empty terminal CHECKPOINT_BOUND frame.
        let mut req_all = ListObjectsRequest::default();
        req_all.at_checkpoint = Some(10);
        req_all.read_mask = Some(FieldMask::from_str("object_id,version,contents"));
        let frames = collect_frames(&service, req_all).await.unwrap();
        assert_eq!(frames.len(), 4);
        for f in &frames[..3] {
            assert!(f.object.is_some());
            assert!(f.cursor.is_some());
            assert!(f.end.is_none());
        }
        assert_eq!(frames[0].object.as_ref().unwrap().version(), 1);
        assert!(frames[3].object.is_none());
        assert!(frames[3].cursor.is_none());
        assert_eq!(
            frames[3].end.as_ref().unwrap().reason(),
            QueryEndReason::CheckpointBound
        );

        // ITEM_LIMIT rides on the last item's frame with no trailing empty frame.
        let mut lim_opts = QueryOptions::default();
        lim_opts.limit = Some(2);
        let mut req_lim = ListObjectsRequest::default();
        req_lim.at_checkpoint = Some(10);
        req_lim.options = Some(lim_opts);
        let lim_frames = collect_frames(&service, req_lim).await.unwrap();
        assert_eq!(lim_frames.len(), 2);
        assert!(lim_frames[0].end.is_none());
        assert!(lim_frames[1].object.is_some());
        assert!(lim_frames[1].cursor.is_some());
        assert_eq!(
            lim_frames[1].end.as_ref().unwrap().reason(),
            QueryEndReason::ItemLimit
        );

        // Filtered negated (`!0x2::b::B`) descending returns [o3, o1] + empty CHECKPOINT_BOUND frame.
        let mut desc_opts = QueryOptions::default();
        desc_opts.ordering = Some(Ordering::Descending as i32);
        let mut req_filt = ListObjectsRequest::default();
        req_filt.at_checkpoint = Some(10);
        req_filt.filter = Some(type_filter("0x2::b::B", true));
        req_filt.options = Some(desc_opts);
        let filt_frames = collect_frames(&service, req_filt).await.unwrap();
        assert_eq!(filt_frames.len(), 3);
        assert_eq!(
            filt_frames[0].object.as_ref().unwrap().object_id(),
            test_object_id(3).to_canonical_string(true)
        );
        assert_eq!(
            filt_frames[1].object.as_ref().unwrap().object_id(),
            test_object_id(1).to_canonical_string(true)
        );
        assert!(filt_frames[2].object.is_none());
        assert_eq!(
            filt_frames[2].end.as_ref().unwrap().reason(),
            QueryEndReason::CheckpointBound
        );

        // Empty matching result yields a single empty frame with end set (CURSOR_BOUND when far cursor set).
        let mut bounded_opts = QueryOptions::default();
        bounded_opts.after = Some(frames[0].cursor.clone().unwrap());
        bounded_opts.before = Some(frames[1].cursor.clone().unwrap());
        let mut req_empty = ListObjectsRequest::default();
        req_empty.options = Some(bounded_opts);
        let empty_frames = collect_frames(&service, req_empty).await.unwrap();
        assert_eq!(empty_frames.len(), 1);
        assert!(empty_frames[0].object.is_none());
        assert!(empty_frames[0].cursor.is_none());
        assert_eq!(
            empty_frames[0].end.as_ref().unwrap().reason(),
            QueryEndReason::CursorBound
        );

        // Reject cursor from ListOwnedObjects.
        let owned_cursor = StateCursor {
            checkpoint: 10,
            key: StateCursorKey::OwnedObjects {
                owner: OwnedObjectOwner::Address(alice),
                key: OwnedObjectKey {
                    object_type: struct_tag("0x1::a::A"),
                    balance: None,
                    object_id: test_object_id(1),
                },
            },
        }
        .encode();
        let mut wrong_opts = QueryOptions::default();
        wrong_opts.after = Some(owned_cursor);
        let mut req_wrong = ListObjectsRequest::default();
        req_wrong.options = Some(wrong_opts);
        assert_eq!(
            list_objects(service.clone(), req_wrong)
                .await
                .err()
                .unwrap()
                .code(),
            tonic::Code::InvalidArgument
        );

        // Missing object version fails stream with pruning_race and emits no QueryEnd frame.
        store.drop_object_version(test_object_id(1), SequenceNumber::from_u64(1));
        let mut req_race = ListObjectsRequest::default();
        req_race.at_checkpoint = Some(10);
        req_race.read_mask = Some(FieldMask::from_str("object_id,contents"));
        let mut stream = list_objects(service.clone(), req_race).await.unwrap().items;
        let mut stream_err = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(frame) => assert!(
                    frame.end.is_none(),
                    "failing stream must never emit QueryEnd"
                ),
                Err(err) => {
                    stream_err = Some(err);
                    break;
                }
            }
        }
        assert_refusal(
            stream_err.expect("expected pruning_race error"),
            tonic::Code::Unavailable,
            ErrorReason::NotReady,
            "pruning_race",
        );
    }

    #[tokio::test]
    async fn streams_across_multiple_64_item_chunks_and_observes_cancellation() {
        let (store, service) = TestStateStore::open(5);
        let alice = test_address(1);
        let type_a = struct_tag("0x1::a::A");
        let type_b = struct_tag("0x2::b::B");
        let mut expected_asc = Vec::with_capacity(130);
        for i in 1u8..=130 {
            let id = test_object_id(i);
            let ty = if i <= 65 {
                type_a.clone()
            } else {
                type_b.clone()
            };
            store.put_object(make_struct_object(
                id,
                1,
                Owner::AddressOwner(alice),
                ty,
                dummy_struct_bytes(id, i as u64),
            ));
            expected_asc.push(id.to_canonical_string(true));
        }
        store.take_snapshot(1);

        // Full ascending stream (>2 chunks) ends with an empty CHECKPOINT_BOUND frame.
        let mut opts = QueryOptions::default();
        opts.limit = Some(1000);
        let mut req = ListObjectsRequest::default();
        req.at_checkpoint = Some(1);
        req.options = Some(opts);
        let frames = collect_frames(&service, req).await.unwrap();
        assert_eq!(frames.len(), 131);
        let got_asc: Vec<_> = frames[..130]
            .iter()
            .map(|f| {
                assert!(f.end.is_none());
                f.object.as_ref().unwrap().object_id().to_owned()
            })
            .collect();
        assert_eq!(got_asc, expected_asc);
        assert!(frames[130].object.is_none());
        assert_eq!(
            frames[130].end.as_ref().unwrap().reason(),
            QueryEndReason::CheckpointBound
        );

        // Descending stream hitting exact 2-chunk boundary (128 = 2 * CHUNK_SIZE) puts ITEM_LIMIT
        // on frame 128 with no duplicates and no trailing empty frame.
        let mut desc_opts = QueryOptions::default();
        desc_opts.limit = Some(128);
        desc_opts.ordering = Some(Ordering::Descending as i32);
        let mut desc_req = ListObjectsRequest::default();
        desc_req.at_checkpoint = Some(1);
        desc_req.options = Some(desc_opts);
        let desc_frames = collect_frames(&service, desc_req).await.unwrap();
        assert_eq!(desc_frames.len(), 128);
        let got_desc: Vec<_> = desc_frames
            .iter()
            .map(|f| f.object.as_ref().unwrap().object_id().to_owned())
            .collect();
        let expected_desc: Vec<_> = expected_asc.iter().rev().take(128).cloned().collect();
        assert_eq!(got_desc, expected_desc);
        assert!(desc_frames[..127].iter().all(|f| f.end.is_none()));
        assert_eq!(
            desc_frames[127].end.as_ref().unwrap().reason(),
            QueryEndReason::ItemLimit
        );

        // A cancelled token makes `read_chunk` bail immediately with Cancelled.
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let err = read_chunk(
            &service,
            ObjectsScanState {
                pinned: Arc::new(
                    resolve_pinned(
                        service.reader.inner().as_ref(),
                        PinSource::AtCheckpoint(1),
                        true,
                    )
                    .unwrap(),
                ),
                bounds: ScanBounds::ByType {
                    lower: Bound::Unbounded,
                    upper: Bound::Unbounded,
                },
            },
            None,
            &FieldMaskTree::from(FieldMask::from_str("object_id")),
            false,
            false,
            QueryEndReason::CheckpointBound,
            ChunkArgs {
                scan_budget: 0,
                chunk_item_limit: CHUNK_SIZE,
                remaining_request_item_limit: CHUNK_SIZE,
                cancel,
            },
        )
        .err()
        .unwrap();
        assert_eq!(err.code(), tonic::Code::Cancelled);
    }

    #[tokio::test]
    async fn owner_and_owner_kind_dispatch_ordering_validation_and_cursor_scoping() {
        use sui_rpc::proto::sui::rpc::v2::owner::OwnerKind;

        use crate::grpc::v2::state_service::test_support::make_coin_object;

        let (store, service) = TestStateStore::open(5);
        let alice = test_address(1);
        let bob = test_address(2);
        let parent = test_object_id(20);

        let sui_coin = struct_tag("0x2::sui::SUI");
        let coin_small = make_coin_object(
            test_object_id(1),
            1,
            Owner::AddressOwner(alice),
            sui_coin.clone(),
            100,
        );
        let coin_big = make_coin_object(
            test_object_id(2),
            1,
            Owner::ConsensusAddressOwner {
                start_version: SequenceNumber::from_u64(1),
                owner: alice,
            },
            sui_coin.clone(),
            500,
        );
        let alice_nft = make_struct_object(
            test_object_id(3),
            1,
            Owner::AddressOwner(alice),
            struct_tag("0x3::nft::Nft"),
            dummy_struct_bytes(test_object_id(3), 3),
        );
        let bob_coin = make_coin_object(
            test_object_id(4),
            1,
            Owner::AddressOwner(bob),
            sui_coin,
            999,
        );
        let child_obj = make_struct_object(
            test_object_id(5),
            1,
            Owner::ObjectOwner(parent.into()),
            struct_tag("0x4::child::Child"),
            dummy_struct_bytes(test_object_id(5), 5),
        );
        let shared_obj = make_struct_object(
            test_object_id(6),
            1,
            Owner::Shared {
                initial_shared_version: SequenceNumber::from_u64(1),
            },
            struct_tag("0x5::shared::Shared"),
            dummy_struct_bytes(test_object_id(6), 6),
        );
        let imm_obj = make_struct_object(
            test_object_id(7),
            1,
            Owner::Immutable,
            struct_tag("0x6::imm::Imm"),
            dummy_struct_bytes(test_object_id(7), 7),
        );
        for obj in [
            coin_small.clone(),
            coin_big,
            alice_nft,
            bob_coin,
            child_obj,
            shared_obj,
            imm_obj,
        ] {
            store.put_object(obj);
        }
        store.take_snapshot(10);

        // `owner` without `owner_kind` defaults to ADDRESS, includes ConsensusAddressOwner,
        // orders coins by balance descending, and serves `balance` index-only.
        let mut req_alice = ListObjectsRequest::default();
        req_alice.at_checkpoint = Some(10);
        req_alice.owner = Some(alice.to_string());
        req_alice.read_mask = Some(FieldMask::from_str("object_id,version,object_type,balance"));
        // Drop coin_small from the object store to prove index-only `balance` avoids loading it.
        store.drop_object_version(coin_small.id(), coin_small.version());
        let alice_frames = collect_frames(&service, req_alice).await.unwrap();
        assert_eq!(alice_frames.len(), 4); // 3 items + terminal CHECKPOINT_BOUND
        let ids: Vec<_> = alice_frames[..3]
            .iter()
            .map(|f| f.object.as_ref().unwrap().object_id().to_owned())
            .collect();
        assert_eq!(
            ids,
            vec![
                test_object_id(2).to_canonical_string(true), // coin_big (500, ConsensusAddress)
                test_object_id(1).to_canonical_string(true), // coin_small (100)
                test_object_id(3).to_canonical_string(true), // alice_nft
            ]
        );
        assert_eq!(alice_frames[0].object.as_ref().unwrap().balance, Some(500));
        assert_eq!(alice_frames[1].object.as_ref().unwrap().balance, Some(100));
        assert_eq!(alice_frames[2].object.as_ref().unwrap().balance, None);
        assert_eq!(
            alice_frames[3].end.as_ref().unwrap().reason(),
            QueryEndReason::CheckpointBound
        );

        // Descending order reverses coin balance order, and resuming via `before` pages cleanly.
        let mut desc_opts = QueryOptions::default();
        desc_opts.ordering = Some(Ordering::Descending as i32);
        desc_opts.limit = Some(2);
        let mut req_desc = ListObjectsRequest::default();
        req_desc.at_checkpoint = Some(10);
        req_desc.owner = Some(alice.to_string());
        req_desc.owner_kind = Some(OwnerKind::Address as i32);
        req_desc.options = Some(desc_opts);
        let page1 = collect_frames(&service, req_desc).await.unwrap();
        assert_eq!(page1.len(), 2);
        assert_eq!(
            page1[0].object.as_ref().unwrap().object_id(),
            test_object_id(3).to_canonical_string(true)
        );
        assert_eq!(
            page1[1].object.as_ref().unwrap().object_id(),
            test_object_id(1).to_canonical_string(true)
        );
        assert_eq!(
            page1[1].end.as_ref().unwrap().reason(),
            QueryEndReason::ItemLimit
        );

        let mut desc_opts2 = QueryOptions::default();
        desc_opts2.ordering = Some(Ordering::Descending as i32);
        desc_opts2.before = page1[1].cursor.clone();
        let mut req_desc2 = ListObjectsRequest::default();
        req_desc2.owner = Some(alice.to_string());
        req_desc2.options = Some(desc_opts2);
        let page2 = collect_frames(&service, req_desc2).await.unwrap();
        assert_eq!(page2.len(), 2);
        assert_eq!(
            page2[0].object.as_ref().unwrap().object_id(),
            test_object_id(2).to_canonical_string(true)
        );
        assert_eq!(
            page2[1].end.as_ref().unwrap().reason(),
            QueryEndReason::CheckpointBound
        );

        // OBJECT, SHARED, and IMMUTABLE kinds dispatch cleanly to `object_by_owner`.
        for (kind, owner, expected_id) in [
            (
                OwnerKind::Object,
                Some(parent.to_canonical_string(true)),
                test_object_id(5),
            ),
            (OwnerKind::Shared, None, test_object_id(6)),
            (OwnerKind::Immutable, None, test_object_id(7)),
        ] {
            let mut req = ListObjectsRequest::default();
            req.at_checkpoint = Some(10);
            req.owner_kind = Some(kind as i32);
            req.owner = owner;
            let frames = collect_frames(&service, req).await.unwrap();
            assert_eq!(frames.len(), 2);
            assert_eq!(
                frames[0].object.as_ref().unwrap().object_id(),
                expected_id.to_canonical_string(true)
            );
        }

        // Owner validation matches ListOwnedObjects rules.
        let invalid_cases = [
            (Some(OwnerKind::Address as i32), None),
            (Some(OwnerKind::Object as i32), None),
            (Some(OwnerKind::Shared as i32), Some(alice.to_string())),
            (Some(OwnerKind::Immutable as i32), Some(alice.to_string())),
            (
                Some(OwnerKind::ConsensusAddress as i32),
                Some(alice.to_string()),
            ),
            (Some(OwnerKind::Unknown as i32), None),
            (None, Some("not-an-address".to_owned())),
        ];
        for (owner_kind, owner) in invalid_cases {
            let mut req = ListObjectsRequest::default();
            req.at_checkpoint = Some(10);
            req.owner_kind = owner_kind;
            req.owner = owner;
            assert_eq!(
                list_objects(service.clone(), req)
                    .await
                    .err()
                    .unwrap()
                    .code(),
                tonic::Code::InvalidArgument
            );
        }

        // Cross-scope cursors are rejected:
        // 1. owner-scoped ListObjects cursor on unscoped ListObjects
        // 2. owner-scoped ListObjects cursor for alice on bob
        // 3. ListOwnedObjects cursor for alice on owner-scoped ListObjects for alice
        // 4. unscoped ListObjects cursor on owner-scoped ListObjects
        let alice_cursor = alice_frames[0].cursor.clone().unwrap();
        let mut unscoped_req = ListObjectsRequest::default();
        unscoped_req.at_checkpoint = Some(10);
        let unscoped_cursor = collect_frames(&service, unscoped_req).await.unwrap()[0]
            .cursor
            .clone()
            .unwrap();
        let owned_listing_cursor = StateCursor {
            checkpoint: 10,
            key: StateCursorKey::OwnedObjects {
                owner: OwnedObjectOwner::Address(alice),
                key: OwnedObjectKey {
                    object_type: struct_tag("0x2::coin::Coin<0x2::sui::SUI>"),
                    balance: Some(500),
                    object_id: test_object_id(2),
                },
            },
        }
        .encode();

        let mismatch_cases = [
            (None, None, alice_cursor.clone()),
            (None, Some(bob.to_string()), alice_cursor),
            (None, Some(alice.to_string()), owned_listing_cursor),
            (None, Some(alice.to_string()), unscoped_cursor),
        ];
        for (owner_kind, owner, cursor) in mismatch_cases {
            let mut opts = QueryOptions::default();
            opts.after = Some(cursor);
            let mut req = ListObjectsRequest::default();
            req.owner_kind = owner_kind;
            req.owner = owner;
            req.options = Some(opts);
            assert_eq!(
                list_objects(service.clone(), req)
                    .await
                    .err()
                    .unwrap()
                    .code(),
                tonic::Code::InvalidArgument
            );
        }
    }

    #[tokio::test]
    async fn owner_scoped_streams_across_multiple_64_item_chunks_in_both_directions() {
        use crate::grpc::v2::state_service::test_support::make_coin_object;

        let (store, service) = TestStateStore::open(5);
        let alice = test_address(1);
        let sui_coin = struct_tag("0x2::sui::SUI");

        // 130 coins across 3 chunks, with equal-balance coins straddling the 64-item boundary
        // (id 64 and id 65 both have balance 500) so resume must preserve both balance and id.
        let mut expected_asc = Vec::with_capacity(130);
        for i in 1u8..=130 {
            let id = test_object_id(i);
            let balance = if i <= 60 {
                1_000
            } else if i <= 70 {
                500
            } else {
                100
            };
            store.put_object(make_coin_object(
                id,
                1,
                Owner::AddressOwner(alice),
                sui_coin.clone(),
                balance,
            ));
            expected_asc.push(id.to_canonical_string(true));
        }
        store.take_snapshot(1);

        let mut opts = QueryOptions::default();
        opts.limit = Some(1000);
        let mut req = ListObjectsRequest::default();
        req.at_checkpoint = Some(1);
        req.owner = Some(alice.to_string());
        req.options = Some(opts);
        let frames = collect_frames(&service, req).await.unwrap();
        assert_eq!(frames.len(), 131);
        let got_asc: Vec<_> = frames[..130]
            .iter()
            .map(|f| f.object.as_ref().unwrap().object_id().to_owned())
            .collect();
        assert_eq!(got_asc, expected_asc);
        assert!(frames[130].object.is_none());
        assert_eq!(
            frames[130].end.as_ref().unwrap().reason(),
            QueryEndReason::CheckpointBound
        );

        let mut desc_opts = QueryOptions::default();
        desc_opts.limit = Some(128);
        desc_opts.ordering = Some(Ordering::Descending as i32);
        let mut desc_req = ListObjectsRequest::default();
        desc_req.at_checkpoint = Some(1);
        desc_req.owner = Some(alice.to_string());
        desc_req.options = Some(desc_opts);
        let desc_frames = collect_frames(&service, desc_req).await.unwrap();
        assert_eq!(desc_frames.len(), 128);
        let got_desc: Vec<_> = desc_frames
            .iter()
            .map(|f| f.object.as_ref().unwrap().object_id().to_owned())
            .collect();
        let expected_desc: Vec<_> = expected_asc.iter().rev().take(128).cloned().collect();
        assert_eq!(got_desc, expected_desc);
        assert!(desc_frames[..127].iter().all(|f| f.end.is_none()));
        assert_eq!(
            desc_frames[127].end.as_ref().unwrap().reason(),
            QueryEndReason::ItemLimit
        );
    }
}
