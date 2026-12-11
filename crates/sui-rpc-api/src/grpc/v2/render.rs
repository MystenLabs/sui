// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use futures::FutureExt;
use move_core_types::account_address::AccountAddress;
use move_core_types::annotated_value::MoveTypeLayout;
use move_core_types::language_storage::{StructTag, TypeTag};
use mysten_common::ZipDebugEqIteratorExt;
use prost_types::Struct;
use sui_package_resolver::error::Error as ResolverError;
use sui_package_resolver::{Limits as ResolverLimits, Package, SyncPackageStore, SyncResolver};
use sui_protocol_config::{Chain, ProtocolConfig, ProtocolVersion, max_across_protocol};
use sui_rpc::{
    field::FieldMaskTree,
    merge::Merge,
    proto::sui::rpc::v2::{
        Bcs, Display, Event, ExecutedTransaction, Object, TransactionEffects, TransactionEvents,
        unchanged_consensus_object::UnchangedConsensusObjectKind,
    },
};
use sui_types::base_types::{EpochId, ObjectID, SequenceNumber};
use sui_types::effects::TransactionEffectsAPI;
use sui_types::full_checkpoint_content::ObjectSet;
use sui_types::is_system_package;
use sui_types::storage::BackingPackageStore;

use crate::RpcService;
use crate::reader::{DisplayStore, StateReader};

/// Upper bound on the summed serialized size of the packages in a [`PackageCache`]. A parsed
/// framework package takes 7 to 11 times its serialized size in memory, so the cache holds
/// roughly 150 MiB at capacity.
const PACKAGE_CACHE_CAPACITY_BYTES: u64 = 16 * 1024 * 1024;

fn resolver_limits() -> ResolverLimits {
    static LIMITS: OnceLock<ResolverLimits> = OnceLock::new();

    LIMITS
        .get_or_init(|| ResolverLimits {
            max_type_argument_depth: max_across_protocol(
                ProtocolConfig::max_type_argument_depth_as_option,
            )
            .unwrap_or(u32::MAX) as usize,
            max_type_argument_width: max_across_protocol(
                ProtocolConfig::max_generic_instantiation_length_as_option,
            )
            .unwrap_or(u32::MAX as u64) as usize,
            max_type_nodes: max_across_protocol(ProtocolConfig::max_type_nodes_as_option)
                .unwrap_or(u32::MAX as u64) as usize,
            max_move_value_depth: max_across_protocol(
                ProtocolConfig::max_move_value_depth_as_option,
            )
            .unwrap_or(u32::MAX as u64) as usize,
            max_type_resolution_work: sui_package_resolver::DEFAULT_MAX_TYPE_RESOLUTION_WORK,
        })
        .clone()
}

/// Parsed Move packages read from the backing store, shared by every render through one
/// [`StateReader`].
///
/// Parsing a package deserializes all of its modules, which costs far more than rendering a
/// value, so renders share parsed packages instead of parsing them per response. The contents at
/// a package id never change, except for system packages, which a protocol upgrade replaces in
/// place at the same id with a higher version. A cached system package is used only while the
/// backing store holds the same version of it.
#[derive(Clone)]
pub(crate) struct PackageCache(moka::sync::Cache<AccountAddress, CachedPackage>);

impl PackageCache {
    pub(crate) fn new() -> Self {
        Self(
            moka::sync::Cache::builder()
                .max_capacity(PACKAGE_CACHE_CAPACITY_BYTES)
                .weigher(|_, cached: &CachedPackage| cached.serialized_size)
                .build(),
        )
    }
}

#[derive(Clone)]
struct CachedPackage {
    version: SequenceNumber,
    serialized_size: u32,
    package: Arc<Package>,
}

impl CachedPackage {
    fn read(object: &sui_types::object::Object) -> sui_package_resolver::Result<Self> {
        let Some(move_package) = object.data.try_as_package() else {
            return Err(ResolverError::NotAPackage(object.id().into()));
        };
        Ok(Self {
            version: move_package.version(),
            serialized_size: u32::try_from(move_package.size()).unwrap_or(u32::MAX),
            package: Arc::new(Package::read_from_package(move_package)?),
        })
    }
}

/// The package store of one render. A package in the render's object overlay comes from the
/// overlay, and any other package from the backing store through the shared [`PackageCache`].
/// Each package is resolved once per render, so every value in a response sees the same version
/// of it.
struct RenderPackageStore<'a> {
    overlay: Option<&'a ObjectSet>,
    backing: Box<dyn BackingPackageStore + Send + Sync + 'a>,
    cache: &'a PackageCache,
    trust_immutable_cache: bool,
    resolved: Mutex<HashMap<AccountAddress, Arc<Package>>>,
}

impl<'a> RenderPackageStore<'a> {
    fn new(
        overlay: Option<&'a ObjectSet>,
        backing: Box<dyn BackingPackageStore + Send + Sync + 'a>,
        cache: &'a PackageCache,
        trust_immutable_cache: bool,
    ) -> Self {
        Self {
            overlay,
            backing,
            cache,
            trust_immutable_cache,
            resolved: Mutex::new(HashMap::new()),
        }
    }

    fn resolve(&self, id: AccountAddress) -> sui_package_resolver::Result<Arc<Package>> {
        let object_id = ObjectID::from(id);

        // Overlay packages stay out of the shared cache: the overlay of a simulated transaction
        // holds packages that never reach the backing store.
        if let Some(object) = self
            .overlay
            .and_then(|overlay| overlay.get_latest(&object_id))
        {
            return Ok(CachedPackage::read(object)?.package);
        }

        let cached = self.cache.0.get(&id);
        if self.trust_immutable_cache
            && let Some(cached) = &cached
            && !is_system_package(id)
        {
            return Ok(cached.package.clone());
        }

        let package_object = self
            .backing
            .get_package_object(&object_id)
            .map_err(|e| ResolverError::Store {
                store: "BackingPackageStore",
                error: e.to_string(),
            })?
            .ok_or(ResolverError::PackageNotFound(id))?;
        let object = package_object.object();
        if let Some(cached) = cached
            && cached.version == object.version()
        {
            return Ok(cached.package);
        }

        let read = CachedPackage::read(object)?;
        self.cache.0.insert(id, read.clone());
        Ok(read.package)
    }
}

impl SyncPackageStore for RenderPackageStore<'_> {
    fn fetch(&self, id: AccountAddress) -> sui_package_resolver::Result<Arc<Package>> {
        let mut resolved = self.resolved.lock().unwrap();
        if let Some(package) = resolved.get(&id) {
            return Ok(package.clone());
        }
        let package = self.resolve(id)?;
        resolved.insert(id, package.clone());
        Ok(package)
    }
}

/// Resolves type layouts for one response against a fixed object overlay.
pub(crate) struct RenderContext<'a> {
    reader: &'a StateReader,
    overlay: Option<&'a ObjectSet>,
    layout_resolver: OnceLock<SyncResolver<RenderPackageStore<'a>>>,
}

impl<'a> RenderContext<'a> {
    pub(crate) fn empty(reader: &'a StateReader) -> Self {
        Self::new(reader, None)
    }

    pub(crate) fn new(reader: &'a StateReader, overlay: Option<&'a ObjectSet>) -> Self {
        Self {
            reader,
            overlay,
            layout_resolver: OnceLock::new(),
        }
    }

    pub(crate) fn type_layout(
        &self,
        type_tag: TypeTag,
    ) -> sui_package_resolver::Result<MoveTypeLayout> {
        self.layout_resolver().type_layout(type_tag)
    }

    fn layout_resolver(&self) -> &SyncResolver<RenderPackageStore<'a>> {
        self.layout_resolver.get_or_init(|| {
            let store = RenderPackageStore::new(
                self.overlay,
                self.reader.inner().layout_package_store(),
                self.reader.package_cache(),
                self.reader.trust_immutable_package_cache(),
            );
            SyncResolver::new_with_limits(store, resolver_limits())
        })
    }
}

impl RpcService {
    pub(crate) fn render_object_to_proto(
        &self,
        object: &sui_types::object::Object,
        read_mask: &FieldMaskTree,
        context: &RenderContext,
    ) -> Object {
        let mut message = Object::default();

        if read_mask.contains(Object::JSON_FIELD) {
            let move_object = object.data.try_as_move();
            message.json = move_object.and_then(|m| {
                self.render_json(&m.type_().clone().into(), m.contents(), context)
                    .map(Box::new)
            });
        }

        if read_mask.contains(Object::DISPLAY_FIELD) {
            message.display = self.render_object_display(object, context).map(Box::new);
        }

        message.merge(object, read_mask);

        message
    }

    /// Render a Move value as JSON.
    fn render_json(
        &self,
        struct_tag: &StructTag,
        contents: &[u8],
        context: &RenderContext,
    ) -> Option<prost_types::Value> {
        let mut budget = self.config.max_json_move_value_size();
        self.render_json_with_budget(struct_tag, contents, context, &mut budget)
    }

    /// Render a Move value as JSON, drawing the size budget from a caller-owned
    /// counter. Endpoints that render many Move values in a single response
    /// (e.g. every event in a checkpoint) share one budget across all renders
    /// to bound the aggregate response memory rather than multiplying the
    /// per-render limit by the number of items. The budget is updated in place
    /// to reflect bytes consumed; once it reaches zero subsequent calls fail
    /// fast and return `None`.
    fn render_json_with_budget(
        &self,
        struct_tag: &StructTag,
        contents: &[u8],
        context: &RenderContext,
        size_budget: &mut usize,
    ) -> Option<prost_types::Value> {
        let layout = context
            .type_layout(TypeTag::Struct(Box::new(struct_tag.clone())))
            .ok()?;

        sui_types::object::rpc_visitor::proto::ProtoVisitor::deserialize_value_with_budget(
            contents,
            &layout,
            size_budget,
        )
        .map_err(|e| tracing::debug!("unable to convert move value to JSON: {e}"))
        .ok()
    }

    fn render_object_display(
        &self,
        object: &sui_types::object::Object,
        context: &RenderContext,
    ) -> Option<Display> {
        let move_object = object.data.try_as_move()?;
        let object_type = &move_object.type_().clone().into();
        let contents = move_object.contents();

        let limits = sui_display::v2::Limits {
            max_depth: self.config.display().max_field_depth(),
            max_nodes: self.config.display().max_format_nodes(),
            max_loads: self.config.display().max_object_loads(),
        };
        let display_object = self.reader.get_display_object_v2_by_type(object_type)?;
        let display_template =
            sui_display::v2::Display::parse(limits, display_object.fields()).ok()?;

        let resolver = context.layout_resolver();
        let layout = resolver.datatype_layout(object_type).ok()?.into_layout();

        let root = sui_display::v2::OwnedSlice::new(layout, contents.to_owned());
        let interpreter =
            sui_display::v2::Interpreter::new(root, DisplayStore::new(&self.reader, resolver));

        let mut display = Display::default();

        // The display api requires that the `sui_display::v2::Store` is async. We know that the
        // Store implementation we are passing in here is fully synchronous, doing db access
        // in-place and as such should never return Poll::Pending.
        match display_template
            .display::<prost_types::Value>(
                self.config.display().max_move_value_depth(),
                self.config.display().max_output_size(),
                &interpreter,
            )
            .now_or_never()
            .unwrap()
        {
            Ok(rendered) => {
                let mut output = Struct::default();
                let mut errors = Struct::default();

                for (field, result) in rendered {
                    match result {
                        Ok(value) => {
                            output.fields.insert(field, value);
                        }
                        Err(e) => {
                            errors.fields.insert(field, e.to_string().into());
                        }
                    }
                }

                if !output.fields.is_empty() {
                    display.set_output(output.fields);
                }

                if !errors.fields.is_empty() {
                    display.set_errors(errors.fields);
                }
            }
            Err(e) => {
                display.set_errors(e.to_string());
            }
        }

        Some(display)
    }

    pub(crate) fn render_events_to_proto(
        &self,
        events: &sui_types::effects::TransactionEvents,
        mask: &FieldMaskTree,
        context: &RenderContext,
    ) -> TransactionEvents {
        let mut message = TransactionEvents::default();

        if mask.contains(TransactionEvents::BCS_FIELD) {
            let mut bcs = Bcs::serialize(&events).unwrap();
            bcs.name = Some("TransactionEvents".to_owned());
            message.bcs = Some(bcs);
        }

        if mask.contains(TransactionEvents::DIGEST_FIELD) {
            message.digest = Some(events.digest().to_string());
        }

        if let Some(event_mask) = mask.subtree(TransactionEvents::EVENTS_FIELD) {
            message.events = events
                .data
                .iter()
                .map(|event| self.render_event_to_proto(event, &event_mask, context))
                .collect();
        }

        message
    }

    pub(crate) fn render_event_to_proto(
        &self,
        event: &sui_types::event::Event,
        mask: &FieldMaskTree,
        context: &RenderContext,
    ) -> Event {
        let mut message = Event::default();

        if mask.contains(Event::PACKAGE_ID_FIELD) {
            message.set_package_id(event.package_id.to_canonical_string(true));
        }

        if mask.contains(Event::MODULE_FIELD) {
            message.set_module(event.transaction_module.to_string());
        }

        if mask.contains(Event::SENDER_FIELD) {
            message.sender = Some(event.sender.to_string());
        }

        if mask.contains(Event::EVENT_TYPE_FIELD) {
            message.event_type = Some(event.type_.to_canonical_string(true));
        }

        if mask.contains(Event::CONTENTS_FIELD) {
            let mut bcs = Bcs::from(event.contents.clone());
            bcs.name = Some(event.type_.to_canonical_string(true));
            message.contents = Some(bcs);
        }

        if mask.contains(Event::JSON_FIELD) {
            message.json = self
                .render_json(&event.type_, &event.contents, context)
                .map(Box::new);
        }

        message
    }

    /// Render clever error information in place, from the package the Move abort in `effects`
    /// happened in, at the version the transaction ran against (see [`ExecutedAt`]).
    pub(crate) fn render_clever_error(
        &self,
        effects: &mut TransactionEffects,
        executed_at: ExecutedAt,
    ) {
        use sui_rpc::proto::sui::rpc::v2::CleverError;
        use sui_rpc::proto::sui::rpc::v2::MoveAbort;
        use sui_rpc::proto::sui::rpc::v2::execution_error::ErrorDetails;

        let Some(move_abort) = effects
            .status
            .as_mut()
            .and_then(|status| status.error.as_mut())
            .and_then(|error| match &mut error.error_details {
                Some(ErrorDetails::Abort(move_abort)) => Some(move_abort),
                _ => None,
            })
        else {
            return;
        };

        fn render(
            service: &RpcService,
            move_abort: &MoveAbort,
            executed_at: ExecutedAt,
        ) -> Option<CleverError> {
            let location = move_abort.location.as_ref()?;
            let abort_code = move_abort.abort_code();
            let package_id = location.package().parse::<sui_sdk_types::Address>().ok()?;
            let module = location.module();

            let object = service.aborting_package(package_id.into(), executed_at)?;
            let package = sui_package_resolver::Package::read_from_object(&object).ok()?;
            let clever_error = package.resolve_clever_error(module, abort_code)?;
            // Checked once the abort code is known to be a clever error, so other aborts cost
            // nothing more.
            if !service.abort_location_names_its_version(&object, executed_at)? {
                return None;
            }

            Some(clever_error_to_proto(clever_error))
        }

        move_abort.clever_error = render(self, move_abort, executed_at);
    }

    /// The package `package_id` at the version a transaction executed at `executed_at` ran
    /// against, or `None` if this node cannot tell that version for certain or does not store it.
    ///
    /// The version at a package ID never changes, except for system packages, which an upgrade
    /// replaces in place. For a transaction in a checkpoint, a system package is resolved as of
    /// that checkpoint; otherwise the latest version is used.
    fn aborting_package(
        &self,
        package_id: ObjectID,
        executed_at: ExecutedAt,
    ) -> Option<sui_types::object::Object> {
        match executed_at {
            ExecutedAt::Checkpoint { checkpoint, epoch } if is_system_package(package_id) => {
                self.system_package_for_checkpoint(package_id, checkpoint, epoch)
            }
            _ => self.reader.inner().get_object(&package_id),
        }
    }

    /// Whether a Move abort whose location names `package`, from a transaction executed at
    /// `executed_at`, ran in `package`'s code, or `None` if this node cannot tell.
    ///
    /// A location names a system package, whose versions share one ID, or a later version of an
    /// upgraded package, whose ID only a storage ID location can name, exactly. A location naming
    /// the first version of an ordinary package may instead name a later version's code (see
    /// [`abort_locations_name_storage_id`]), so it needs the protocol version the transaction ran
    /// at: a past epoch's from the rpc indexes, the live epoch's from the live system state.
    fn abort_location_names_its_version(
        &self,
        package: &sui_types::object::Object,
        executed_at: ExecutedAt,
    ) -> Option<bool> {
        use sui_types::sui_system_state::SuiSystemStateTrait;

        let move_package = package.data.try_as_package()?;
        if is_system_package(package.id()) || move_package.original_package_id() != package.id() {
            return Some(true);
        }

        let live_epoch_protocol_version = || {
            let system_state = self.reader.get_system_state().ok()?;
            Some((system_state.epoch(), system_state.protocol_version()))
        };
        let protocol_version = match executed_at {
            ExecutedAt::LatestState => live_epoch_protocol_version()?.1,
            ExecutedAt::Checkpoint { epoch, .. } => {
                let indexed = self
                    .reader
                    .inner()
                    .indexes()
                    .and_then(|indexes| indexes.get_epoch_info(epoch).ok().flatten())
                    .and_then(|info| info.protocol_version);
                match indexed {
                    Some(protocol_version) => protocol_version,
                    None => {
                        let (live_epoch, protocol_version) = live_epoch_protocol_version()?;
                        (live_epoch == epoch).then_some(protocol_version)?
                    }
                }
            }
        };
        Some(abort_locations_name_storage_id(protocol_version))
    }

    /// System package `package_id` at the version the transactions in `checkpoint`, of `epoch`,
    /// ran against, or `None` if this node cannot tell that version for certain or does not
    /// store it.
    ///
    /// Only the end-of-epoch transaction upgrades system packages, and it is the last
    /// transaction of its epoch's last checkpoint. The transactions in `checkpoint`, the
    /// end-of-epoch transaction included, therefore ran against the version in force at the end
    /// of the checkpoint before it, which is also the version in force at the first checkpoint
    /// of their epoch.
    fn system_package_for_checkpoint(
        &self,
        package_id: ObjectID,
        checkpoint: u64,
        epoch: EpochId,
    ) -> Option<sui_types::object::Object> {
        // Only genesis, which cannot abort, is in checkpoint 0.
        let previous_checkpoint = checkpoint.checked_sub(1)?;
        let store = self.reader.inner();

        // The latest version is the one in force when it was written before `checkpoint`. It
        // was if the checkpoint that wrote it is known and lower, or if `epoch` is the current
        // epoch and the writer did not execute in it: then the writer ran in an earlier epoch,
        // whose system package writes all precede `epoch`'s first checkpoint. The writer's
        // checkpoint is unknown once pruned, briefly while an upgrade's checkpoint is being
        // executed, and always on validators; the current epoch is unknown to stores outside a
        // node. Otherwise the package-version index answers.
        let latest = store.get_object(&package_id)?;
        let written_before_checkpoint = store
            .get_transaction_checkpoint(&latest.previous_transaction)
            .is_some_and(|written| written < checkpoint)
            || store
                .executed_in_current_epoch(&latest.previous_transaction)
                .is_some_and(|(current_epoch, executed)| current_epoch == epoch && !executed);
        if written_before_checkpoint {
            return Some(latest);
        }

        // The index names the version only once it has indexed `previous_checkpoint` and is not
        // backfilling history after a restore.
        self.reader
            .at_checkpoint_upper_bound()
            .ok()?
            .check(previous_checkpoint)
            .ok()?;
        let (version, storage_id) = store
            .indexes()?
            .get_package_at_checkpoint(package_id, previous_checkpoint)
            .ok()??;
        let package = store.get_object_by_key(&storage_id, SequenceNumber::from_u64(version))?;
        // Pruning past `previous_checkpoint` during the reads above may have removed the index
        // rows or the object version they rely on.
        self.reader
            .at_checkpoint_lower_bound()
            .ok()?
            .check(previous_checkpoint)
            .ok()?;
        Some(package)
    }

    pub(crate) fn render_effects_to_proto(
        &self,
        effects: &sui_types::effects::TransactionEffects,
        unchanged_loaded_runtime_objects: &[sui_types::storage::ObjectKey],
        objects: &ObjectSet,
        mask: &FieldMaskTree,
        executed_at: ExecutedAt,
    ) -> TransactionEffects {
        // TODO consider inlining this function here to avoid needing to do the extra parsing below
        let mut message = TransactionEffects::merge_from(effects, mask);

        if mask.contains(TransactionEffects::UNCHANGED_LOADED_RUNTIME_OBJECTS_FIELD) {
            message.unchanged_loaded_runtime_objects = unchanged_loaded_runtime_objects
                .iter()
                .map(Into::into)
                .collect();
        }

        self.annotate_effects(&mut message, objects, mask, executed_at);

        message
    }

    /// Fill the effects fields that `TransactionEffects::merge_from` cannot: object types (see
    /// `annotate_effects_object_types`) and the clever error of a Move abort.
    pub(crate) fn annotate_effects(
        &self,
        effects: &mut TransactionEffects,
        objects: &ObjectSet,
        mask: &FieldMaskTree,
        executed_at: ExecutedAt,
    ) {
        annotate_effects_object_types(effects, objects, mask);
        self.render_clever_error(effects, executed_at);
    }

    /// Fill the parts of an `ExecutedTransaction` in `checkpoint`, merged from checkpoint data,
    /// that `merge_from` cannot: effects object types and clever errors (see
    /// [`Self::annotate_effects`]) and event JSON, which needs the package
    /// resolver. Event JSON draws from `json_budget`, which the caller shares
    /// across every event in one response.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn annotate_checkpoint_transaction(
        &self,
        message: &mut ExecutedTransaction,
        transaction: &sui_types::full_checkpoint_content::ExecutedTransaction,
        checkpoint: u64,
        objects: &ObjectSet,
        mask: &FieldMaskTree,
        json_budget: &mut usize,
        context: &RenderContext,
    ) {
        if let Some(effects_mask) = mask.subtree(ExecutedTransaction::EFFECTS_FIELD)
            && let Some(effects) = message.effects.as_mut()
        {
            self.annotate_effects(
                effects,
                objects,
                &effects_mask,
                ExecutedAt::Checkpoint {
                    checkpoint,
                    epoch: transaction.effects.executed_epoch(),
                },
            );
        }

        if let Some(events_mask) = mask.subtree(ExecutedTransaction::EVENTS_FIELD)
            && let Some(event_mask) = events_mask.subtree(TransactionEvents::EVENTS_FIELD)
            && event_mask.contains(Event::JSON_FIELD)
            && let Some(rendered) = message.events.as_mut()
            && let Some(events) = &transaction.events
        {
            for (event_message, event) in rendered.events.iter_mut().zip_debug_eq(&events.data) {
                event_message.json = self
                    .render_json_with_budget(&event.type_, &event.contents, context, json_budget)
                    .map(Box::new);
            }
        }
    }
}

/// When a transaction whose effects are rendered executed, which decides the system package
/// versions its clever error is resolved against.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ExecutedAt {
    /// Against this node's latest state, in the request being answered: execution and
    /// simulation.
    LatestState,
    /// In `checkpoint`, of `epoch`.
    Checkpoint { checkpoint: u64, epoch: EpochId },
}

/// Whether the Move aborts of transactions run at `protocol_version` name the aborting package by
/// its storage ID.
///
/// Before the `resolve_abort_locations_to_package_id` feature, an abort named the package by its
/// runtime ID, which is the ID of the package's first version, even when the abort happened in
/// the code of a later version. The package at the named ID is then not necessarily the one that
/// aborted.
pub fn abort_locations_name_storage_id(protocol_version: u64) -> bool {
    // The feature is enabled at the same protocol version on every chain and stays enabled, so
    // a version newer than this binary knows has it too.
    static FIRST_VERSION: LazyLock<Option<u64>> = LazyLock::new(|| {
        (ProtocolVersion::MIN.as_u64()..=ProtocolVersion::MAX.as_u64()).find(|version| {
            ProtocolConfig::get_for_version((*version).into(), Chain::Unknown)
                .resolve_abort_locations_to_package_id()
        })
    });
    FIRST_VERSION.is_some_and(|first| protocol_version >= first)
}

/// `clever_error` as the `CleverError` proto message.
pub fn clever_error_to_proto(
    clever_error: sui_package_resolver::CleverError,
) -> sui_rpc::proto::sui::rpc::v2::CleverError {
    use sui_rpc::proto::sui::rpc::v2::clever_error;

    let mut clever_error_message = sui_rpc::proto::sui::rpc::v2::CleverError::default();

    match clever_error.error_info {
        sui_package_resolver::ErrorConstants::None => {}
        sui_package_resolver::ErrorConstants::Rendered {
            identifier,
            constant,
        } => {
            clever_error_message.constant_name = Some(identifier);
            clever_error_message.value = Some(clever_error::Value::Rendered(constant));
        }
        sui_package_resolver::ErrorConstants::Raw { identifier, bytes } => {
            clever_error_message.constant_name = Some(identifier);
            clever_error_message.value = Some(clever_error::Value::Raw(bytes.into()));
        }
    }

    clever_error_message.error_code = clever_error.error_code.map(Into::into);
    clever_error_message.line_number = Some(clever_error.source_line_number.into());

    clever_error_message
}

/// Set `object_type` on the changed objects and on the read-only-root unchanged consensus objects
/// of `effects`, from the object version each one names in `objects`.
///
/// Only a read-only root names a version the transaction loaded. The consensus-stream-ended kinds
/// name the version at which the stream ended, `Cancelled` a sentinel version, and `PerEpochConfig`
/// no version. Callers pass object sets of different scope, up to a whole checkpoint's, and a
/// checkpoint-wide set can hold such a version because another transaction in the checkpoint wrote
/// it. Those entries therefore get no type from any caller.
fn annotate_effects_object_types(
    effects: &mut TransactionEffects,
    objects: &ObjectSet,
    mask: &FieldMaskTree,
) {
    if mask.contains(TransactionEffects::CHANGED_OBJECTS_FIELD) {
        for changed_object in effects.changed_objects.iter_mut() {
            let Ok(object_id) = changed_object.object_id().parse::<ObjectID>() else {
                continue;
            };

            if let Some(object) = objects.get(&sui_types::storage::ObjectKey(
                object_id,
                changed_object
                    .input_version_opt()
                    .unwrap_or_else(|| changed_object.output_version())
                    .into(),
            )) {
                changed_object.set_object_type(object_type_to_string(object.into()));
            }
        }
    }

    if mask.contains(TransactionEffects::UNCHANGED_CONSENSUS_OBJECTS_FIELD) {
        // The `Merge` of effects fills every field of an unchanged consensus entry, so `kind` is
        // set whichever of its fields the read mask selects.
        for unchanged_consensus_object in effects.unchanged_consensus_objects.iter_mut() {
            if unchanged_consensus_object.kind() != UnchangedConsensusObjectKind::ReadOnlyRoot {
                continue;
            }
            let Ok(object_id) = unchanged_consensus_object.object_id().parse::<ObjectID>() else {
                continue;
            };

            if let Some(object) = objects.get(&sui_types::storage::ObjectKey(
                object_id,
                unchanged_consensus_object.version().into(),
            )) {
                unchanged_consensus_object.set_object_type(object_type_to_string(object.into()));
            }
        }
    }
}

fn object_type_to_string(object_type: sui_types::base_types::ObjectType) -> String {
    match object_type {
        sui_types::base_types::ObjectType::Package => "package".to_owned(),
        sui_types::base_types::ObjectType::Struct(move_object_type) => {
            move_object_type.to_canonical_string(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use move_binary_format::CompiledModule;
    use move_binary_format::file_format::basic_test_module;
    use move_core_types::identifier::Identifier;
    use prost_types::FieldMask;
    use sui_rpc::field::FieldMaskUtil;
    use sui_types::MOVE_STDLIB_ADDRESS;
    use sui_types::base_types::TransactionDigest;
    use sui_types::digests::ObjectDigest;
    use sui_types::effects::UnchangedConsensusKind;
    use sui_types::error::SuiResult;
    use sui_types::execution_status::ExecutionStatus;
    use sui_types::gas::GasCostSummary;
    use sui_types::object::Object as StoredObject;
    use sui_types::object::Owner;
    use sui_types::storage::{ObjectKey, PackageObject};

    use super::*;
    use crate::reader::tests::{commit_every_pipeline, record_restore_state};

    /// A module `<address>::<name>` that defines `struct Bar { x: u64 }`.
    fn module(address: AccountAddress, name: &str) -> CompiledModule {
        let mut module = basic_test_module();
        module.address_identifiers[0] = address;
        module.identifiers[0] = Identifier::new(name).unwrap();
        module
    }

    /// The `0x1` system package at `version`, with one module per name in `modules`.
    fn stdlib_package(version: u64, modules: &[&str]) -> StoredObject {
        let modules: Vec<_> = modules
            .iter()
            .map(|name| module(MOVE_STDLIB_ADDRESS, name))
            .collect();
        StoredObject::new_system_package(
            &modules,
            SequenceNumber::from_u64(version),
            vec![],
            TransactionDigest::genesis_marker(),
        )
    }

    /// A non-system package at `0x42` with one module `a`.
    fn user_package() -> StoredObject {
        StoredObject::new_package_for_testing(
            &[module(AccountAddress::from_suffix(0x42), "a")],
            TransactionDigest::genesis_marker(),
            [],
        )
        .unwrap()
    }

    /// A backing store holding the latest version of each package, which a test can replace.
    #[derive(Default)]
    struct TestPackageStore {
        packages: Mutex<BTreeMap<ObjectID, StoredObject>>,
        reads: AtomicUsize,
    }

    impl TestPackageStore {
        fn put(&self, package: StoredObject) {
            self.packages.lock().unwrap().insert(package.id(), package);
        }
    }

    impl BackingPackageStore for TestPackageStore {
        fn get_package_object(&self, package_id: &ObjectID) -> SuiResult<Option<PackageObject>> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(self
                .packages
                .lock()
                .unwrap()
                .get(package_id)
                .cloned()
                .map(PackageObject::new))
        }
    }

    /// Resolves the layout of `type_tag` in a render of its own, as one response does.
    fn render_layout(
        store: &TestPackageStore,
        cache: &PackageCache,
        overlay: Option<&ObjectSet>,
        type_tag: &str,
    ) -> sui_package_resolver::Result<MoveTypeLayout> {
        SyncResolver::new(RenderPackageStore::new(
            overlay,
            Box::new(store),
            cache,
            true,
        ))
        .type_layout(type_tag.parse().unwrap())
    }

    #[test]
    fn render_uses_system_package_upgraded_in_store() {
        let store = TestPackageStore::default();
        let cache = PackageCache::new();
        store.put(stdlib_package(1, &["a"]));
        render_layout(&store, &cache, None, "0x1::a::Bar").unwrap();
        render_layout(&store, &cache, None, "0x1::b::Bar").unwrap_err();

        store.put(stdlib_package(2, &["a", "b"]));
        render_layout(&store, &cache, None, "0x1::b::Bar").unwrap();
    }

    #[test]
    fn renders_share_unchanged_system_package() {
        let store = TestPackageStore::default();
        let cache = PackageCache::new();
        store.put(stdlib_package(1, &["a"]));
        let fetch = || {
            RenderPackageStore::new(None, Box::new(&store), &cache, true)
                .fetch(MOVE_STDLIB_ADDRESS)
                .unwrap()
        };

        assert!(Arc::ptr_eq(&fetch(), &fetch()));
    }

    #[test]
    fn renders_share_parsed_non_system_package() {
        let store = TestPackageStore::default();
        let cache = PackageCache::new();
        store.put(user_package());

        render_layout(&store, &cache, None, "0x42::a::Bar").unwrap();
        render_layout(&store, &cache, None, "0x42::a::Bar").unwrap();
        assert_eq!(store.reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn live_render_rechecks_backing_store_and_reuses_parsed_package() {
        let store = TestPackageStore::default();
        let cache = PackageCache::new();
        store.put(user_package());

        let fetch = || {
            RenderPackageStore::new(None, Box::new(&store), &cache, false)
                .fetch(AccountAddress::from_hex_literal("0x42").unwrap())
                .unwrap()
        };
        let first = fetch();
        let second = fetch();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(store.reads.load(Ordering::Relaxed), 2);

        // Removing the package (as an end-of-epoch revert does for uncommitted packages)
        // immediately surfaces `PackageNotFound` instead of serving the cached entry.
        store.packages.lock().unwrap().clear();
        assert!(
            RenderPackageStore::new(None, Box::new(&store), &cache, false)
                .fetch(AccountAddress::from_hex_literal("0x42").unwrap())
                .is_err()
        );
    }

    #[test]
    fn render_prefers_latest_overlay_package_over_cached_package() {
        let store = TestPackageStore::default();
        let cache = PackageCache::new();
        store.put(stdlib_package(1, &["a"]));
        render_layout(&store, &cache, None, "0x1::a::Bar").unwrap();
        // An end-of-epoch checkpoint holds both the version a system package upgrade read and
        // the version it wrote.
        let mut overlay = ObjectSet::default();
        overlay.insert(stdlib_package(1, &["a"]));
        overlay.insert(stdlib_package(2, &["a", "b"]));

        render_layout(&store, &cache, Some(&overlay), "0x1::b::Bar").unwrap();
    }

    #[test]
    fn overlay_package_stays_out_of_shared_cache() {
        let store = TestPackageStore::default();
        let cache = PackageCache::new();
        let mut overlay = ObjectSet::default();
        overlay.insert(user_package());

        render_layout(&store, &cache, Some(&overlay), "0x42::a::Bar").unwrap();
        render_layout(&store, &cache, None, "0x42::a::Bar").unwrap_err();
    }

    #[test]
    fn only_read_only_root_unchanged_consensus_objects_get_object_type() {
        let read_only_root = ObjectID::random();
        let stream_ended = ObjectID::random();
        let version = SequenceNumber::from_u64(7);
        let effects = sui_types::effects::TransactionEffects::new_from_execution_v2(
            ExecutionStatus::Success,
            0,
            GasCostSummary::default(),
            vec![
                (
                    read_only_root,
                    UnchangedConsensusKind::ReadOnlyRoot((version, ObjectDigest::MIN)),
                ),
                (
                    stream_ended,
                    UnchangedConsensusKind::MutateConsensusStreamEnded(version),
                ),
            ],
            TransactionDigest::genesis_marker(),
            SequenceNumber::from_u64(8),
            BTreeMap::new(),
            None,
            None,
            vec![],
        );
        // A checkpoint-wide set: it also holds the stream-ended object at the entry's version,
        // as it does when another transaction in the checkpoint wrote that version.
        let mut objects = ObjectSet::default();
        for id in [read_only_root, stream_ended] {
            objects.insert(StoredObject::with_id_owner_version_for_testing(
                id,
                version,
                Owner::Shared {
                    initial_shared_version: version,
                },
            ));
        }
        // The mask selects `object_type` without `kind`.
        let mask = FieldMaskTree::from(FieldMask::from_str(
            "unchanged_consensus_objects.object_type",
        ));
        let mut message = TransactionEffects::merge_from(&effects, &mask);

        annotate_effects_object_types(&mut message, &objects, &mask);

        let object_type = |id: ObjectID| {
            message
                .unchanged_consensus_objects
                .iter()
                .find(|object| object.object_id() == id.to_canonical_string(true))
                .unwrap()
                .object_type_opt()
                .map(str::to_owned)
        };
        let read_only_root_object = objects.get(&ObjectKey(read_only_root, version)).unwrap();
        assert_eq!(
            object_type(read_only_root),
            Some(object_type_to_string(read_only_root_object.into())),
        );
        assert_eq!(object_type(stream_ended), None);
    }

    /// The checkpoint whose end-of-epoch transaction upgrades `0x1` to version 2.
    const UPGRADE_CHECKPOINT: u64 = 10;

    /// An `RpcService` over an rpc-store in which genesis, in checkpoint 0, wrote `0x1` at
    /// version 1, and the end-of-epoch transaction of `UPGRADE_CHECKPOINT` upgraded it to
    /// version 2. The package-version index has a row for each version, but its watermarks
    /// start uncommitted.
    struct UpgradedStdlib {
        _dir: tempfile::TempDir,
        db: sui_consistent_store::Db,
        schema: Arc<sui_rpc_store::RpcStoreSchema>,
        service: RpcService,
    }

    impl UpgradedStdlib {
        /// The fixture, with version 1's object stored only if `store_version_1`.
        fn new(store_version_1: bool) -> Self {
            use sui_rpc_store::schema::primitives::{U64Be, U64Varint};
            use sui_rpc_store::schema::{
                objects, package_versions, tx_metadata_by_seq, tx_seq_by_digest,
            };

            let dir = tempfile::tempdir().unwrap();
            let (db, schema) = sui_consistent_store::Db::open::<sui_rpc_store::RpcStoreSchema>(
                dir.path(),
                sui_consistent_store::DbOptions::default(),
            )
            .unwrap();
            let schema = Arc::new(schema);

            let mut batch = db.batch();
            let writes = [
                (1, TransactionDigest::new([1; 32]), 0, 0),
                (2, upgrade_transaction(), 1, UPGRADE_CHECKPOINT),
            ];
            for (version, digest, tx_seq, checkpoint) in writes {
                let package = StoredObject::new_system_package(
                    &[module(MOVE_STDLIB_ADDRESS, "a")],
                    SequenceNumber::from_u64(version),
                    vec![],
                    digest,
                );
                if version != 1 || store_version_1 {
                    let key = objects::Key {
                        id: package.id(),
                        version: package.version(),
                    };
                    batch
                        .put(&schema.objects, &key, &objects::store(&package))
                        .unwrap();
                }
                let (key, value) =
                    package_versions::store(package.id(), version, package.id(), checkpoint);
                batch.put(&schema.package_versions, &key, &value).unwrap();
                batch
                    .put(
                        &schema.tx_seq_by_digest,
                        &tx_seq_by_digest::Key(digest),
                        &U64Varint(tx_seq),
                    )
                    .unwrap();
                let metadata = tx_metadata_by_seq::Metadata {
                    digest,
                    checkpoint_seq: checkpoint,
                    ckpt_position: 0,
                    event_count: 0,
                    timestamp_ms: 0,
                };
                batch
                    .put(
                        &schema.tx_metadata_by_seq,
                        &U64Be(tx_seq),
                        &tx_metadata_by_seq::store(&metadata),
                    )
                    .unwrap();
            }
            // `RpcService::new` reads the chain id.
            batch
                .put(
                    &sui_consistent_store::FrameworkSchema::new(db.clone()).chain_ids,
                    &sui_consistent_store::PipelineTaskKey::new("test"),
                    &sui_consistent_store::ChainId([1; 32]),
                )
                .unwrap();
            batch.commit().unwrap();

            let service = RpcService::new(Arc::new(sui_rpc_store::RpcStoreReader::new(
                db.clone(),
                schema.clone(),
            )));
            Self {
                _dir: dir,
                db,
                schema,
                service,
            }
        }

        /// The version of `package_id` a clever error raised by a transaction executed at
        /// `executed_at` resolves against, if any.
        fn version_for(&self, package_id: ObjectID, executed_at: ExecutedAt) -> Option<u64> {
            self.service
                .aborting_package(package_id, executed_at)
                .map(|package| package.version().value())
        }

        /// The version of `0x1` a clever error raised by a transaction in `checkpoint` resolves
        /// against, if any.
        fn stdlib_version_in(&self, checkpoint: u64) -> Option<u64> {
            self.version_for(
                ObjectID::from(MOVE_STDLIB_ADDRESS),
                ExecutedAt::Checkpoint {
                    checkpoint,
                    epoch: 0,
                },
            )
        }

        /// Prune object history below `lowest_available`.
        fn prune(&self, lowest_available: u64) {
            use sui_rpc_store::schema::pruning_watermark;

            let (key, value) = pruning_watermark::store(&pruning_watermark::Watermarks {
                tx_seq_lo: 0,
                checkpoint_lo: lowest_available,
            });
            let mut batch = self.db.batch();
            batch
                .put(&self.schema.pruning_watermark, &key, &value)
                .unwrap();
            batch.commit().unwrap();
        }

        /// Remove the record of the checkpoint the upgrade transaction is in, as after pruning
        /// it, or before its checkpoint has finished executing.
        fn forget_upgrade_checkpoint(&self) {
            let mut batch = self.db.batch();
            batch
                .delete(
                    &self.schema.tx_seq_by_digest,
                    &sui_rpc_store::schema::tx_seq_by_digest::Key(upgrade_transaction()),
                )
                .unwrap();
            batch.commit().unwrap();
        }
    }

    /// The end-of-epoch transaction of `UPGRADE_CHECKPOINT`, which upgrades `0x1`.
    fn upgrade_transaction() -> TransactionDigest {
        TransactionDigest::new([2; 32])
    }

    /// When the checkpoint that wrote the latest version is unknown, it may be the transaction's
    /// own or a later one, so even a transaction after the upgrade needs the package-version
    /// index.
    #[test]
    fn latest_system_package_from_unknown_checkpoint_needs_index() {
        let fixture = UpgradedStdlib::new(true);
        fixture.forget_upgrade_checkpoint();

        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT + 1), None);

        commit_every_pipeline(&fixture.db, UPGRADE_CHECKPOINT);
        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT + 1), Some(2));
        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT), Some(1));
    }

    /// A validator records neither the checkpoint of a transaction nor rpc indexes, only which
    /// transactions executed in its current epoch. A transaction of the current epoch ran
    /// against the latest version unless that version's writer executed in the current epoch.
    /// A transaction of an earlier epoch cannot be resolved, nor can any transaction on a store
    /// that does not report the current epoch.
    #[test]
    fn validator_resolves_current_epoch_transactions_by_epoch() {
        let versions = [
            (1, TransactionDigest::new([1; 32])),
            (2, upgrade_transaction()),
        ];
        let objects = versions
            .into_iter()
            .map(|(version, writer)| {
                StoredObject::new_system_package(
                    &[module(MOVE_STDLIB_ADDRESS, "a")],
                    SequenceNumber::from_u64(version),
                    vec![],
                    writer,
                )
            })
            .collect::<Vec<_>>();
        let version_in = |current_epoch: Option<(EpochId, Vec<TransactionDigest>)>,
                          epoch: EpochId| {
            crate::stub_store::StubStore {
                objects: objects.clone(),
                current_epoch,
                ..crate::stub_store::StubStore::new()
            }
            .into_service()
            .aborting_package(
                ObjectID::from(MOVE_STDLIB_ADDRESS),
                ExecutedAt::Checkpoint {
                    checkpoint: 20,
                    epoch,
                },
            )
            .map(|package| package.version().value())
        };

        assert_eq!(version_in(Some((1, vec![])), 1), Some(2));
        assert_eq!(version_in(Some((1, vec![])), 0), None);
        assert_eq!(version_in(Some((1, vec![upgrade_transaction()])), 1), None);
        assert_eq!(version_in(None, 1), None);
    }

    /// A transaction after the upgrade checkpoint ran against the latest version, which is
    /// served without the package-version index. A transaction in or before the upgrade
    /// checkpoint needs the index, which has not committed a checkpoint, so its clever error is
    /// omitted. Execution and simulation always use the latest version.
    #[test]
    fn system_package_written_before_checkpoint_needs_no_index() {
        let fixture = UpgradedStdlib::new(true);

        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT + 1), Some(2));
        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT), None);
        assert_eq!(fixture.stdlib_version_in(1), None);
        assert_eq!(
            fixture.version_for(ObjectID::from(MOVE_STDLIB_ADDRESS), ExecutedAt::LatestState),
            Some(2),
        );
    }

    /// Transactions in the upgrade checkpoint and before it ran against the replaced version,
    /// which the package-version index names once it has indexed the checkpoint before theirs.
    #[test]
    fn system_package_upgraded_at_or_after_checkpoint_comes_from_index() {
        let fixture = UpgradedStdlib::new(true);

        commit_every_pipeline(&fixture.db, UPGRADE_CHECKPOINT - 2);
        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT - 1), Some(1));
        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT), None);

        commit_every_pipeline(&fixture.db, UPGRADE_CHECKPOINT - 1);
        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT), Some(1));
        assert_eq!(fixture.stdlib_version_in(1), Some(1));
        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT + 1), Some(2));
    }

    /// While a restore's history backfill is pending, the package-version index cannot name the
    /// replaced version, so the clever error is omitted.
    #[test]
    fn system_package_from_index_is_omitted_during_restore_backfill() {
        let fixture = UpgradedStdlib::new(true);
        commit_every_pipeline(&fixture.db, 20);
        record_restore_state(
            &fixture.db,
            &["object_version_by_checkpoint"],
            sui_consistent_store::restore_state::State::InProgress(
                sui_consistent_store::restore_state::InProgress::default(),
            ),
        );

        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT), None);
        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT + 1), Some(2));
    }

    /// A replaced version this node does not store, as on a node that keeps only each object's
    /// latest version, omits the clever error.
    #[test]
    fn unstored_system_package_version_is_omitted() {
        let fixture = UpgradedStdlib::new(false);
        commit_every_pipeline(&fixture.db, 20);

        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT), None);
    }

    /// Once pruning passes the end of the checkpoint before the transaction's, the version the
    /// index names may be gone or wrong, so the clever error is omitted even though the version
    /// is still loaded.
    #[test]
    fn system_package_pruned_past_checkpoint_is_omitted() {
        let fixture = UpgradedStdlib::new(true);
        commit_every_pipeline(&fixture.db, 20);

        fixture.prune(UPGRADE_CHECKPOINT);
        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT), Some(1));

        fixture.prune(UPGRADE_CHECKPOINT + 1);
        assert_eq!(fixture.stdlib_version_in(UPGRADE_CHECKPOINT), None);
    }

    /// An ordinary package is read by its ID whatever checkpoint the transaction is in, without
    /// the package-version index.
    #[test]
    fn ordinary_package_is_read_by_id() {
        let fixture = UpgradedStdlib::new(true);
        let package = user_package();
        let mut batch = fixture.db.batch();
        let key = sui_rpc_store::schema::objects::Key {
            id: package.id(),
            version: package.version(),
        };
        batch
            .put(
                &fixture.schema.objects,
                &key,
                &sui_rpc_store::schema::objects::store(&package),
            )
            .unwrap();
        batch.commit().unwrap();

        assert_eq!(
            fixture.version_for(
                package.id(),
                ExecutedAt::Checkpoint {
                    checkpoint: UPGRADE_CHECKPOINT,
                    epoch: 0,
                },
            ),
            Some(package.version().value()),
        );
    }

    /// A location naming an ordinary package's first version names the code that aborted only in
    /// an epoch whose aborts name packages by storage ID, and is unknown in an epoch whose
    /// protocol version this node does not know. A location naming a later version of an
    /// upgraded package always names the code that aborted.
    #[test]
    fn abort_location_names_its_version_by_protocol_version() {
        use sui_rpc_store::schema::epochs;
        use sui_rpc_store::schema::primitives::U64Be;
        use sui_types::object::Data;

        let fixture = UpgradedStdlib::new(true);
        let mut batch = fixture.db.batch();
        for (epoch, protocol_version) in [(0, 47), (1, 48)] {
            batch
                .put(
                    &fixture.schema.epochs,
                    &U64Be(epoch),
                    &epochs::start(protocol_version, 0, 0, Some(0), None),
                )
                .unwrap();
        }
        batch.commit().unwrap();

        let first = user_package();
        let Data::Package(first_package) = &first.data else {
            unreachable!("user_package builds a package");
        };
        let upgraded = StoredObject::new_package_from_data(
            Data::Package(
                first_package
                    .new_upgraded(
                        ObjectID::from_single_byte(0x43),
                        &[module(AccountAddress::from_suffix(0x42), "a")],
                        &ProtocolConfig::get_for_max_version_UNSAFE(),
                        [],
                    )
                    .unwrap(),
            ),
            TransactionDigest::genesis_marker(),
        );
        let names_its_version = |package: &StoredObject, epoch| {
            fixture.service.abort_location_names_its_version(
                package,
                ExecutedAt::Checkpoint {
                    checkpoint: UPGRADE_CHECKPOINT,
                    epoch,
                },
            )
        };

        assert_eq!(names_its_version(&first, 0), Some(false));
        assert_eq!(names_its_version(&first, 1), Some(true));
        assert_eq!(names_its_version(&first, 2), None);
        assert_eq!(names_its_version(&upgraded, 2), Some(true));
    }
}
