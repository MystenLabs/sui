// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! A request's snapshot of the chain at checkpoint C, its served height, for the simulate core and
//! the Move VM, which read storage synchronously.
//!
//! [`SnapshotStore::run_blocking`] runs a closure on tokio's blocking pool with a
//! [`BlockingSnapshot`], the only type that implements the synchronous storage traits. A read that
//! misses the request's caches blocks its thread on a BigTable read with `Handle::block_on`. That
//! is sound on a blocking-pool thread and panics on an async worker thread, so the closure is the
//! only place where a blocking read can happen.
//!
//! Every read is bounded by C:
//!
//! - The latest version of an object is its version at C in `object_versions_by_checkpoint`, read
//!   from `objects_v2`.
//! - A version is visible only if it is at or below the object's version at C. A version written
//!   after C can name children and packages that BigTable does not hold yet.
//! - A row of `objects_v2` read by its version is read without a bound, and the store then treats
//!   a row that a checkpoint above C wrote as absent. The row of a version never changes once
//!   written, so the kvstore client's read cache can serve one row to requests at every C. A
//!   bound in the read itself would limit the cached row to requests at the same C.
//! - A child read clamps the VM's version bound to the child's version at C. The search for the
//!   newest row at or below a version carries C to BigTable, because its answer depends on C.
//! - A system package is read at its version at C. A user package is read at C, and a process-wide
//!   cache serves it to later requests at or above a checkpoint where it existed (see
//!   [`super::package_cache`]).
//! - An owned input, and an object the VM receives, must be at its version at C. A transaction
//!   that consumed an older version has run, so validators refuse the older version with
//!   `ObjectVersionUnavailableForConsumption`. A fullnode reads the older version until it prunes
//!   it.
//!
//! A read that fails poisons the store. The store records the first failure. It answers that
//! read, and every later read that misses the request's caches, as if the object did not exist,
//! and later reads do not go to BigTable. It never returns an error to the VM for a failed read,
//! because the Move runtime turns a storage error into an invariant violation, which panics in
//! debug builds. `run_blocking` discards the closure's result if the store was poisoned, because an
//! absent object changes what the simulate core and the VM decide, and returns the recorded
//! failure instead.
//!
//! Each read is bounded by a per-read timeout and by the request's deadline, and dropping the
//! `run_blocking` future cancels the read in flight and every later one. The kvstore client already
//! retries a failed `ReadRows` attempt on other channels, so the store does not retry.
//!
//! Before the request runs, [`SnapshotStore::prefetch`] can read objects that the request names
//! into the same caches, concurrently, so that the request does not block on them one at a time.
//! It reads at C too, so a prefetched object is the object a blocking read would return. A
//! prefetch read that fails records nothing, and the request reads the object again if it needs
//! it, so the prefetch never changes what a request decides.
//!
//! Two kinds of state that a fullnode keeps per epoch are not in BigTable: the markers of objects
//! already received, and the markers of consensus streams that ended. A receiving input is read at
//! its version at C, so an object already received at the version the transaction names has moved
//! past it, and the input checks refuse the transaction with
//! `ObjectVersionUnavailableForConsumption`, or `ObjectNotFound` if the object was removed. A
//! fullnode in the same epoch reads it as previously received and runs the transaction. A shared
//! input whose consensus stream ended is not found.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::StreamExt;
use futures::TryStreamExt;
use futures::future::join_all;
use mysten_common::ZipDebugEqIteratorExt;
use sui_core::accumulators::funds_read::AccountFundsRead;
use sui_core::transaction_simulation::SimulationInputLoader;
use sui_kvstore::ObjectStatus;
use sui_kvstore::tables::objects::ObjectVersionRow;
use sui_kvstore::tables::objects_v2::ObjectsV2Row;
use sui_rpc_api::RpcError;
use sui_types::SUI_ACCUMULATOR_ROOT_OBJECT_ID;
use sui_types::accumulator_root::AccumulatorObjId;
use sui_types::accumulator_root::AccumulatorValue;
use sui_types::accumulator_root::U128;
use sui_types::base_types::EpochId;
use sui_types::base_types::ObjectID;
use sui_types::base_types::ObjectRef;
use sui_types::base_types::SequenceNumber;
use sui_types::digests::ObjectDigest;
use sui_types::digests::TransactionDigest;
use sui_types::error::SuiError;
use sui_types::error::SuiErrorKind;
use sui_types::error::SuiResult;
use sui_types::error::UserInputError;
use sui_types::is_system_package;
use sui_types::messages_checkpoint::CheckpointSequenceNumber;
use sui_types::object::Object;
use sui_types::object::Owner;
use sui_types::storage::BackingPackageStore;
use sui_types::storage::ObjectKey;
use sui_types::storage::ObjectStore;
use sui_types::storage::PackageObject;
use sui_types::storage::ParentSync;
use sui_types::storage::RuntimeObjectResolver;
use sui_types::transaction::InputObjectKind;
use sui_types::transaction::InputObjects;
use sui_types::transaction::ObjectReadResult;
use sui_types::transaction::ReceivingObjectReadResult;
use sui_types::transaction::ReceivingObjects;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::time::Instant;
use tonic::Code;
use tracing::debug;
use tracing::warn;

use super::package_cache::PackageCache;
use crate::bigtable_client::BigTableClient;

/// The bounds on each BigTable read of a snapshot.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReadLimits {
    /// How long one read may take.
    pub(crate) read_timeout: Duration,
    /// When the request runs out of time. No read runs past it.
    pub(crate) deadline: Instant,
}

/// A request's snapshot at checkpoint C. See the module documentation.
pub(crate) struct SnapshotStore {
    inner: Arc<Inner>,
}

/// What a request did through its snapshot: the BigTable reads it made, by the stage of the
/// request that made them, how the simulation used the prefetch, how long it blocked, and how
/// many times it executed the transaction. A multi-get counts as one read.
#[derive(Debug, Default)]
pub(crate) struct RequestCounts {
    prefetch: AtomicU64,
    prefetch_failures: AtomicU64,
    /// The objects whose version the prefetch read, and which the simulation has not looked up.
    prefetched: Mutex<HashSet<ObjectID>>,
    prefetch_hits: AtomicU64,
    prefetch_misses: AtomicU64,
    blocking: AtomicU64,
    blocked_nanos: AtomicU64,
    executions: AtomicU64,
    /// The kind of the failure that poisoned the store, if one did.
    failure: OnceLock<&'static str>,
}

/// A read failed, and the store is poisoned. The store records the failure itself.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Poisoned;

/// The store as the simulate core and the Move VM read it, on a blocking-pool thread. Only
/// [`SnapshotStore::run_blocking`] creates one.
pub(crate) struct BlockingSnapshot<'a> {
    inner: &'a Inner,
    handle: Handle,
}

struct Inner {
    client: BigTableClient,
    checkpoint: CheckpointSequenceNumber,
    packages: Arc<PackageCache>,
    limits: ReadLimits,
    /// Becomes `true` when the request is cancelled.
    cancelled: watch::Sender<bool>,
    counts: Arc<RequestCounts>,
    /// Set at the first failed read and never cleared. Each read checks it without the lock on
    /// `failure`.
    poisoned: AtomicBool,
    failure: Mutex<Option<SnapshotFailure>>,
    versions: Mutex<HashMap<ObjectID, VersionAtCheckpoint>>,
    rows: Mutex<HashMap<ObjectKey, Option<Row>>>,
    /// The newest row at or below a version, by `(id, version)`.
    newest_rows: Mutex<HashMap<(ObjectID, SequenceNumber), NewestRow>>,
}

/// An object's version and status at the end of C, or `None` if it did not exist yet.
type VersionAtCheckpoint = Option<(SequenceNumber, ObjectStatus)>;

/// The newest `objects_v2` row of an object at or below a version, and that row's version.
type NewestRow = Option<(SequenceNumber, Row)>;

/// An `objects_v2` row, read with its contents.
#[derive(Clone)]
enum Row {
    Live(Object),
    Removed,
}

/// Why a snapshot's read failed.
#[derive(Debug)]
enum SnapshotFailure {
    Read {
        read: String,
        error: RpcError,
    },
    TimedOut {
        read: String,
        timeout: Duration,
    },
    DeadlineExceeded {
        read: String,
    },
    Cancelled,
    /// BigTable's rows disagree with each other, or hold a value that cannot be what they claim.
    Inconsistent(String),
}

impl SnapshotFailure {
    /// The kind of the failure, as the metrics label it.
    fn kind(&self) -> &'static str {
        match self {
            SnapshotFailure::Read { .. } => "read_error",
            SnapshotFailure::TimedOut { .. } => "read_timeout",
            SnapshotFailure::DeadlineExceeded { .. } => "deadline",
            SnapshotFailure::Cancelled => "cancelled",
            SnapshotFailure::Inconsistent(_) => "inconsistent",
        }
    }
}

/// Sets a store's cancellation flag when dropped.
struct CancelOnDrop(Arc<Inner>);

impl SnapshotStore {
    /// A snapshot at `checkpoint` that reads through `client`, the request's BigTable client.
    pub(crate) fn new(
        client: BigTableClient,
        checkpoint: CheckpointSequenceNumber,
        packages: Arc<PackageCache>,
        limits: ReadLimits,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                client,
                checkpoint,
                packages,
                limits,
                cancelled: watch::Sender::new(false),
                counts: Arc::new(RequestCounts::default()),
                poisoned: AtomicBool::new(false),
                failure: Mutex::new(None),
                versions: Mutex::new(HashMap::new()),
                rows: Mutex::new(HashMap::new()),
                newest_rows: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// The counts of what the request did through this store, which stay readable after
    /// [`Self::run_blocking`] consumes the store.
    pub(crate) fn counts(&self) -> Arc<RequestCounts> {
        self.inner.counts.clone()
    }

    /// Read into the request's caches, before the request runs, the versions at C of `ids` and
    /// the rows of those that were live at C, with every read ending by `until`. Returns the
    /// objects among `ids` that were live at C and that the request's caches now hold.
    ///
    /// The version reads run concurrently, and then one multi-get reads the rows. An ID whose
    /// version the caches hold is not read again. A user package that the process-wide cache
    /// serves at C is not read at all, and a system package that it holds at its version at C is
    /// read only for that version. Either goes into the request's caches from there, so that a
    /// read of it as an object, as the core reads a package that it resolves, does not block.
    ///
    /// A read that fails, times out, or returns a row that does not decode leaves its objects out
    /// of the caches, and the store records no failure, only its count. A row that does not decode
    /// ends the multi-get, which leaves out the rows after it as well. A request that needs one of
    /// the objects reads it again, and fails as it would have without the prefetch if that read
    /// fails too.
    pub(crate) async fn prefetch(
        &self,
        ids: impl IntoIterator<Item = ObjectID>,
        until: Instant,
    ) -> Vec<Object> {
        let inner = &self.inner;
        let checkpoint = inner.checkpoint;
        let until = until.min(inner.limits.deadline);
        let ids: BTreeSet<ObjectID> = ids.into_iter().collect();
        let mut found = Vec::new();
        if inner.poisoned.load(Ordering::Acquire) || Instant::now() >= until {
            return found;
        }

        let mut pending = Vec::new();
        let mut unversioned = Vec::new();
        {
            let mut versions = inner.versions.lock().expect("versions lock poisoned");
            let mut rows = inner.rows.lock().expect("rows lock poisoned");
            for id in ids {
                // A user package has one version, which no transaction removes, and the cache
                // serves it only at or above a checkpoint where it existed.
                if let Some(package) = inner.packages.user(id, checkpoint) {
                    let object = Object::from(package);
                    let version = object.version();
                    versions
                        .entry(id)
                        .or_insert(Some((version, ObjectStatus::Live)));
                    rows.entry(ObjectKey(id, version))
                        .or_insert_with(|| Some(Row::Live(object.clone())));
                    found.push(object);
                    continue;
                }
                pending.push(id);
                if !versions.contains_key(&id) {
                    unversioned.push(id);
                }
            }
        }
        let read_timeout = inner.limits.read_timeout;
        let read_versions = unversioned.iter().map(|id| {
            inner.counts.prefetch.fetch_add(1, Ordering::Relaxed);
            let read = inner
                .client
                .get_object_version_at_checkpoint(*id, checkpoint);
            async move { (*id, read_until(read, read_timeout, until).await) }
        });
        for (id, version) in join_all(read_versions).await {
            match version {
                Ok(version) => {
                    if let Entry::Vacant(entry) = inner
                        .versions
                        .lock()
                        .expect("versions lock poisoned")
                        .entry(id)
                    {
                        entry.insert(version);
                        inner
                            .counts
                            .prefetched
                            .lock()
                            .expect("prefetched lock poisoned")
                            .insert(id);
                    }
                }
                Err(error) => {
                    inner
                        .counts
                        .prefetch_failures
                        .fetch_add(1, Ordering::Relaxed);
                    debug!(%id, checkpoint, "prefetching a version failed: {error}");
                }
            }
        }

        let mut unread = Vec::new();
        {
            let versions = inner.versions.lock().expect("versions lock poisoned");
            let mut rows = inner.rows.lock().expect("rows lock poisoned");
            for id in pending {
                let Some(Some((version, ObjectStatus::Live))) = versions.get(&id) else {
                    continue;
                };
                let key = ObjectKey(id, *version);
                if let Some(row) = rows.get(&key) {
                    found.extend(row.clone().and_then(Row::into_live));
                } else if is_system_package(id)
                    && let Some(package) = inner.packages.system(id, *version)
                {
                    let object = Object::from(package);
                    rows.insert(key, Some(Row::Live(object.clone())));
                    found.push(object);
                } else {
                    unread.push(key);
                }
            }
        }
        if unread.is_empty() {
            return found;
        }
        inner.counts.prefetch.fetch_add(1, Ordering::Relaxed);
        // Each row is cached as it arrives, so the rows before a row that does not decode, or
        // before `until`, stay cached. A row written after C is left out, as a missing row is.
        let read_rows = async {
            let mut rows = inner
                .client
                .get_objects_v2_rows_stream(unread, None, true)
                .await?;
            while let Some(row) = rows.next().await {
                let decoded = row
                    .map_err(|error| error.to_string())
                    .and_then(|(key, row)| match Row::visible_at(row, checkpoint) {
                        Ok(row) => Ok((key, row)),
                        Err(error) => Err(format!("{}@{}: {error}", key.0, key.1)),
                    });
                match decoded {
                    Ok((_, None)) => {}
                    Ok((key, Some(row))) => {
                        found.extend(row.clone().into_live());
                        inner
                            .rows
                            .lock()
                            .expect("rows lock poisoned")
                            .entry(key)
                            .or_insert(Some(row));
                    }
                    Err(error) => {
                        inner
                            .counts
                            .prefetch_failures
                            .fetch_add(1, Ordering::Relaxed);
                        debug!(
                            checkpoint,
                            "reading a prefetched objects_v2 row failed: {error}"
                        );
                    }
                }
            }
            Ok(())
        };
        if let Err(error) = read_until(read_rows, read_timeout, until).await {
            inner
                .counts
                .prefetch_failures
                .fetch_add(1, Ordering::Relaxed);
            debug!(checkpoint, "prefetching objects_v2 rows failed: {error}");
        }
        found
    }

    /// Run `f` on tokio's blocking pool with this store's [`BlockingSnapshot`], and return its
    /// result, or the failure that poisoned the store, if a read failed.
    ///
    /// Dropping the returned future cancels `f`'s reads: the read in flight ends, and every later
    /// read fails at once. `f` itself runs until it returns.
    ///
    /// A panic in `f` resumes on the caller's task, as a panic in the caller itself would, so it
    /// is never mistaken for a failed read. The exception is a panic after a failed read: an
    /// answer that the failure made absent can reach a check that panics in debug builds
    /// (`debug_fatal!`), so that panic reports the failed read.
    pub(crate) async fn run_blocking<R, F>(self, f: F) -> Result<R, RpcError>
    where
        F: FnOnce(&BlockingSnapshot<'_>) -> R + Send + 'static,
        R: Send + 'static,
    {
        let _cancel = CancelOnDrop(self.inner.clone());
        let inner = self.inner.clone();
        let handle = Handle::current();
        let task = tokio::task::spawn_blocking(move || {
            f(&BlockingSnapshot {
                inner: &inner,
                handle,
            })
        });
        let result = match task.await {
            Ok(result) => result,
            Err(error) if error.is_panic() => {
                if let Some(failure) = self.inner.take_failure() {
                    warn!("a simulation panicked after a read of its snapshot failed");
                    return Err(failure.into());
                }
                std::panic::resume_unwind(error.into_panic())
            }
            // A blocking task is cancelled only when the runtime shuts down.
            Err(error) => {
                return Err(RpcError::new(
                    Code::Unavailable,
                    format!("the simulation's blocking task was cancelled: {error}"),
                ));
            }
        };
        match self.inner.take_failure() {
            Some(failure) => Err(failure.into()),
            None => Ok(result),
        }
    }
}

impl RequestCounts {
    /// The reads that [`SnapshotStore::prefetch`] made, before the request ran.
    pub(crate) fn prefetch(&self) -> u64 {
        self.prefetch.load(Ordering::Relaxed)
    }

    /// The prefetch's reads that failed or timed out, and the rows they returned that do not
    /// decode.
    pub(crate) fn prefetch_failures(&self) -> u64 {
        self.prefetch_failures.load(Ordering::Relaxed)
    }

    /// The objects whose version the prefetch read and the simulation then looked up.
    pub(crate) fn prefetch_hits(&self) -> u64 {
        self.prefetch_hits.load(Ordering::Relaxed)
    }

    /// The objects whose version the simulation read itself, with a blocking read, because the
    /// prefetch had not read it.
    pub(crate) fn prefetch_misses(&self) -> u64 {
        self.prefetch_misses.load(Ordering::Relaxed)
    }

    /// The objects whose version the prefetch read and the simulation has not looked up.
    pub(crate) fn prefetch_unused(&self) -> u64 {
        self.prefetched
            .lock()
            .expect("prefetched lock poisoned")
            .len() as u64
    }

    /// Logical BigTable reads that blocked the request's thread while it ran.
    pub(crate) fn blocking(&self) -> u64 {
        self.blocking.load(Ordering::Relaxed)
    }

    /// The time that the request's thread spent blocked on BigTable reads.
    pub(crate) fn blocked(&self) -> Duration {
        Duration::from_nanos(self.blocked_nanos.load(Ordering::Relaxed))
    }

    /// The executions of the transaction that the simulation ran.
    pub(crate) fn executions(&self) -> u64 {
        self.executions.load(Ordering::Relaxed)
    }

    /// The kind of the failure that poisoned the store, if one did: `read_error`,
    /// `read_timeout`, `deadline`, `cancelled`, or `inconsistent`.
    pub(crate) fn failure(&self) -> Option<&'static str> {
        self.failure.get().copied()
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancelled.send_replace(true);
    }
}

impl Inner {
    /// Record `failure`, unless the store already holds one, and poison the store.
    fn poison(&self, failure: SnapshotFailure) -> Poisoned {
        let mut recorded = self.failure.lock().expect("snapshot failure lock poisoned");
        if recorded.is_none() {
            // `run_blocking` takes the recorded failure before the request's metrics record it,
            // so the counts keep its kind.
            let _ = self.counts.failure.set(failure.kind());
            *recorded = Some(failure);
        }
        self.poisoned.store(true, Ordering::Release);
        Poisoned
    }

    fn take_failure(&self) -> Option<SnapshotFailure> {
        self.failure
            .lock()
            .expect("snapshot failure lock poisoned")
            .take()
    }

    fn inconsistent(&self, message: String) -> Poisoned {
        self.poison(SnapshotFailure::Inconsistent(message))
    }
}

impl From<SnapshotFailure> for RpcError {
    fn from(failure: SnapshotFailure) -> Self {
        match failure {
            // The read's error passes through with the read named. BigTable errors arrive as
            // `Internal`, as kv-rpc's other methods report them, and carry no details to keep.
            SnapshotFailure::Read { read, error } => {
                let code = error.code();
                let message = error.into_status_proto().message;
                RpcError::new(code, format!("failed to read {read}: {message}"))
            }
            SnapshotFailure::TimedOut { read, timeout } => RpcError::new(
                Code::Unavailable,
                format!("the read of {read} timed out after {timeout:?}"),
            ),
            SnapshotFailure::DeadlineExceeded { read } => RpcError::new(
                Code::DeadlineExceeded,
                format!("the request's deadline passed while reading {read}"),
            ),
            // The store records a cancellation only after the `run_blocking` future is dropped, so
            // no caller receives this error today.
            SnapshotFailure::Cancelled => {
                RpcError::new(Code::Cancelled, "the request was cancelled")
            }
            SnapshotFailure::Inconsistent(message) => RpcError::new(Code::Internal, message),
        }
    }
}

/// The input loader returns this error to stop at its first failed read, and the simulate core
/// returns it. No client sees it: `run_blocking` reports the store's recorded failure instead of
/// the result of a closure that read a poisoned store.
impl From<Poisoned> for SuiError {
    fn from(Poisoned: Poisoned) -> Self {
        SuiErrorKind::Storage("a read of the simulation's snapshot failed".to_owned()).into()
    }
}

/// A [`sui_rpc_api::grpc::v2::transaction_execution_service::simulate::SimulationBackend`] read
/// returns this error to stop the simulate core at its first failed read. No client sees it, for
/// the same reason as the `SuiError` above.
impl From<Poisoned> for RpcError {
    fn from(Poisoned: Poisoned) -> Self {
        RpcError::new(Code::Internal, "a read of the simulation's snapshot failed")
    }
}

impl Row {
    /// `read`, a row read with its contents, if it was written by the end of `checkpoint`.
    fn visible_at(
        read: ObjectsV2Row,
        checkpoint: CheckpointSequenceNumber,
    ) -> Result<Option<Self>, RpcError> {
        if read.checkpoint > checkpoint {
            return Ok(None);
        }
        Self::from_read(read.row).map(Some)
    }

    fn from_read(row: ObjectVersionRow) -> Result<Self, RpcError> {
        match row {
            ObjectVersionRow::Live(Some(object)) => Ok(Row::Live(object)),
            ObjectVersionRow::Live(None) => Err(RpcError::new(
                Code::Internal,
                "a live objects_v2 row read with its contents has none",
            )),
            ObjectVersionRow::Tombstone(_) => Ok(Row::Removed),
        }
    }

    fn into_live(self) -> Option<Object> {
        match self {
            Row::Live(object) => Some(object),
            Row::Removed => None,
        }
    }
}

impl BlockingSnapshot<'_> {
    /// Run `read`, described by `describe` for errors, on this thread, within the request's read
    /// limits. A failure poisons the store.
    fn block_on<T>(
        &self,
        describe: impl Fn() -> String,
        read: impl Future<Output = Result<T, RpcError>>,
    ) -> Result<T, Poisoned> {
        let inner = self.inner;
        if inner.poisoned.load(Ordering::Acquire) {
            return Err(Poisoned);
        }
        let limits = inner.limits;
        let now = Instant::now();
        // `timeout_at` polls the read once before it checks its deadline, which would start a
        // read past the request's deadline.
        if now >= limits.deadline {
            return Err(inner.poison(SnapshotFailure::DeadlineExceeded { read: describe() }));
        }
        let read_deadline = (now + limits.read_timeout).min(limits.deadline);
        let mut cancelled = inner.cancelled.subscribe();
        inner.counts.blocking.fetch_add(1, Ordering::Relaxed);
        let outcome = self.handle.block_on(async {
            tokio::select! {
                biased;
                // The sender lives in `inner`, so `wait_for` ends only when the flag is set.
                // The service ends a request at its deadline on the same timer tick as the read's
                // own timer, and either can be first.
                _ = cancelled.wait_for(|cancelled| *cancelled) => {
                    if Instant::now() >= limits.deadline {
                        Err(SnapshotFailure::DeadlineExceeded { read: describe() })
                    } else {
                        Err(SnapshotFailure::Cancelled)
                    }
                }
                result = tokio::time::timeout_at(read_deadline, read) => match result {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(error)) => Err(SnapshotFailure::Read { read: describe(), error }),
                    Err(_) if read_deadline == limits.deadline => {
                        Err(SnapshotFailure::DeadlineExceeded { read: describe() })
                    }
                    Err(_) => Err(SnapshotFailure::TimedOut {
                        read: describe(),
                        timeout: limits.read_timeout,
                    }),
                },
            }
        });
        let blocked = u64::try_from(now.elapsed().as_nanos()).unwrap_or(u64::MAX);
        inner
            .counts
            .blocked_nanos
            .fetch_add(blocked, Ordering::Relaxed);
        outcome.map_err(|failure| inner.poison(failure))
    }

    /// `id`'s version and status at the end of C.
    pub(super) fn version_at_checkpoint(
        &self,
        id: ObjectID,
    ) -> Result<VersionAtCheckpoint, Poisoned> {
        let inner = self.inner;
        if let Some(version) = inner
            .versions
            .lock()
            .expect("versions lock poisoned")
            .get(&id)
            .copied()
        {
            if inner
                .counts
                .prefetched
                .lock()
                .expect("prefetched lock poisoned")
                .remove(&id)
            {
                inner.counts.prefetch_hits.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(version);
        }
        inner.counts.prefetch_misses.fetch_add(1, Ordering::Relaxed);
        let checkpoint = inner.checkpoint;
        let version = self.block_on(
            || format!("the version of {id} at checkpoint {checkpoint}"),
            inner
                .client
                .get_object_version_at_checkpoint(id, checkpoint),
        )?;
        inner
            .versions
            .lock()
            .expect("versions lock poisoned")
            .insert(id, version);
        Ok(version)
    }

    /// The `objects_v2` row at `key`, if one was written by the end of C.
    fn row(&self, key: ObjectKey) -> Result<Option<Row>, Poisoned> {
        let inner = self.inner;
        if let Some(row) = inner.rows.lock().expect("rows lock poisoned").get(&key) {
            return Ok(row.clone());
        }
        let row = self.block_on(
            || format!("the objects_v2 row of {} at version {}", key.0, key.1),
            async {
                let rows: Vec<_> = inner
                    .client
                    .get_objects_v2_rows_stream(vec![key], None, true)
                    .await?
                    .try_collect()
                    .await?;
                match rows.into_iter().find(|(found, _)| *found == key) {
                    Some((_, row)) => Row::visible_at(row, inner.checkpoint),
                    None => Ok(None),
                }
            },
        )?;
        inner
            .rows
            .lock()
            .expect("rows lock poisoned")
            .insert(key, row.clone());
        Ok(row)
    }

    /// The newest `objects_v2` row of `id` at or below `bound` written by the end of C, and its
    /// version.
    fn newest_row(&self, id: ObjectID, bound: SequenceNumber) -> Result<NewestRow, Poisoned> {
        let inner = self.inner;
        let key = (id, bound);
        if let Some(row) = inner
            .newest_rows
            .lock()
            .expect("newest rows lock poisoned")
            .get(&key)
        {
            return Ok(row.clone());
        }
        let row = self.block_on(
            || format!("the newest objects_v2 row of {id} at or below version {bound}"),
            async {
                inner
                    .client
                    .get_newest_object_v2(id, bound, Some(inner.checkpoint), true)
                    .await?
                    .map(|(version, row)| Ok((version, Row::from_read(row.row)?)))
                    .transpose()
            },
        )?;
        inner
            .newest_rows
            .lock()
            .expect("newest rows lock poisoned")
            .insert(key, row.clone());
        Ok(row)
    }

    /// `id` at `version`, where the version index says it was `status` at the end of C: the
    /// object if it was live, and `None` if it was removed. A live version without a live row
    /// means that the index and `objects_v2` disagree, which poisons the store.
    fn indexed(
        &self,
        id: ObjectID,
        version: SequenceNumber,
        status: ObjectStatus,
    ) -> Result<Option<Object>, Poisoned> {
        if status != ObjectStatus::Live {
            return Ok(None);
        }
        match self.row(ObjectKey(id, version))? {
            Some(Row::Live(object)) => Ok(Some(object)),
            _ => Err(self.inner.inconsistent(format!(
                "object_versions_by_checkpoint names {id} at version {version} as live at \
                 checkpoint {}, but objects_v2 has no live row for it",
                self.inner.checkpoint
            ))),
        }
    }

    /// Count an execution of the transaction against this snapshot.
    pub(crate) fn count_execution(&self) {
        self.inner.counts.executions.fetch_add(1, Ordering::Relaxed);
    }

    /// `Err` if a read of the store has failed. A read through a trait that cannot carry the error
    /// answers "absent" instead, which its caller can tell apart from a missing object only here.
    pub(crate) fn ensure_unpoisoned(&self) -> Result<(), Poisoned> {
        if self.inner.poisoned.load(Ordering::Acquire) {
            return Err(Poisoned);
        }
        Ok(())
    }

    /// `id` as of C, if it was live at the end of C.
    pub(crate) fn latest(&self, id: ObjectID) -> Result<Option<Object>, Poisoned> {
        let Some((version, status)) = self.version_at_checkpoint(id)? else {
            return Ok(None);
        };
        self.indexed(id, version, status)
    }

    /// `id` at `version`, if that version is visible at C and live.
    fn at_version(
        &self,
        id: ObjectID,
        version: SequenceNumber,
    ) -> Result<Option<Object>, Poisoned> {
        let Some((at_checkpoint, status)) = self.version_at_checkpoint(id)? else {
            return Ok(None);
        };
        if version > at_checkpoint {
            return Ok(None);
        }
        if version == at_checkpoint {
            return self.indexed(id, version, status);
        }
        // The object may never have had `version`, so a missing row is not a disagreement.
        Ok(self.row(ObjectKey(id, version))?.and_then(Row::into_live))
    }

    /// `id` at `version`, if `version` is its version at C and it is live there: the only version
    /// of an object that a transaction can consume or receive.
    fn current_at(
        &self,
        id: ObjectID,
        version: SequenceNumber,
    ) -> Result<Option<Object>, Poisoned> {
        match self.version_at_checkpoint(id)? {
            Some((at_checkpoint, status)) if at_checkpoint == version => {
                self.indexed(id, version, status)
            }
            _ => Ok(None),
        }
    }

    /// The newest version of `id` at or below `bound` that is visible at C, if it is live.
    fn at_or_below(&self, id: ObjectID, bound: SequenceNumber) -> Result<Option<Object>, Poisoned> {
        let Some((at_checkpoint, status)) = self.version_at_checkpoint(id)? else {
            return Ok(None);
        };
        // The versions between the one at C and `bound` were written after C.
        if bound >= at_checkpoint {
            return self.indexed(id, at_checkpoint, status);
        }
        Ok(self
            .newest_row(id, bound)?
            .and_then(|(_, row)| row.into_live()))
    }

    /// The package `id` as of C, which may be a Move object instead of a package.
    fn package(&self, id: ObjectID) -> Result<Option<Object>, Poisoned> {
        let packages = &self.inner.packages;
        let object = if is_system_package(id) {
            let Some((version, status)) = self.version_at_checkpoint(id)? else {
                return Ok(None);
            };
            if let Some(package) = packages.system(id, version) {
                return Ok(Some(package.into()));
            }
            self.indexed(id, version, status)?
        } else {
            if let Some(package) = packages.user(id, self.inner.checkpoint) {
                return Ok(Some(package.into()));
            }
            self.latest(id)?
        };
        if let Some(object) = &object
            && object.is_package()
        {
            packages.insert(PackageObject::new(object.clone()), self.inner.checkpoint);
        }
        Ok(object)
    }

    /// The reference of `id`'s version at C, with the digest that marks a removal if it was
    /// removed there.
    fn latest_ref_or_tombstone(&self, id: ObjectID) -> Result<Option<ObjectRef>, Poisoned> {
        let Some((version, status)) = self.version_at_checkpoint(id)? else {
            return Ok(None);
        };
        Ok(match status {
            ObjectStatus::Live => self
                .indexed(id, version, status)?
                .map(|object| object.compute_object_reference()),
            ObjectStatus::Deleted => Some((id, version, ObjectDigest::OBJECT_DIGEST_DELETED)),
            ObjectStatus::Wrapped => Some((id, version, ObjectDigest::OBJECT_DIGEST_WRAPPED)),
        })
    }

    /// The transaction's inputs, read as a fullnode reads them to sign a transaction: packages and
    /// consensus objects first, then owned objects, each kind in order, failing at the first one
    /// that is missing. An owned input must be at its version at C.
    fn read_inputs(
        &self,
        input_object_kinds: &[InputObjectKind],
        receiving_object_refs: &[ObjectRef],
    ) -> SuiResult<(InputObjects, ReceivingObjects)> {
        let mut inputs = vec![None; input_object_kinds.len()];
        for (input, kind) in inputs.iter_mut().zip_debug_eq(input_object_kinds) {
            match kind {
                InputObjectKind::MovePackage(id) => {
                    let Some(object) = self.package(*id)? else {
                        return Err(kind.object_not_found_error().into());
                    };
                    let package = as_package(*id, object)?;
                    *input = Some(ObjectReadResult::new(*kind, Object::from(package).into()));
                }
                InputObjectKind::SharedMoveObject { id, .. } => match self.latest(*id)? {
                    // An object that left consensus, or came back with a new start version, has
                    // another full ID.
                    Some(object) if object.full_id() == kind.full_object_id() => {
                        *input = Some(ObjectReadResult::new(*kind, object.into()));
                    }
                    _ => return Err(kind.object_not_found_error().into()),
                },
                InputObjectKind::ImmOrOwnedMoveObject(_) => {}
            }
        }
        for (input, kind) in inputs.iter_mut().zip_debug_eq(input_object_kinds) {
            let InputObjectKind::ImmOrOwnedMoveObject(object_ref) = kind else {
                continue;
            };
            let (id, version, _) = *object_ref;
            let Some(object) = self.current_at(id, version)? else {
                return Err(self.owned_input_error(object_ref)?.into());
            };
            *input = Some(ObjectReadResult::new(*kind, object.into()));
        }

        let mut receiving = Vec::with_capacity(receiving_object_refs.len());
        for object_ref in receiving_object_refs {
            // `check_transaction_input` checks the version and digest.
            let (id, version, _) = *object_ref;
            let Some(object) = self.latest(id)? else {
                return Err(UserInputError::ObjectNotFound {
                    object_id: id,
                    version: Some(version),
                }
                .into());
            };
            receiving.push(ReceivingObjectReadResult::new(*object_ref, object.into()));
        }

        let inputs: Vec<_> = inputs
            .into_iter()
            .map(|input| input.expect("every input is read or the read returned"))
            .collect();
        Ok((inputs.into(), receiving.into()))
    }

    /// Why the owned input `object_ref` cannot be read, as a fullnode reports it: its version is
    /// unavailable if the object has passed it, and otherwise it is not found.
    fn owned_input_error(&self, object_ref: &ObjectRef) -> Result<UserInputError, Poisoned> {
        let (object_id, version, _) = *object_ref;
        Ok(match self.latest(object_id)? {
            Some(live) if live.version() >= version => {
                UserInputError::ObjectVersionUnavailableForConsumption {
                    provided_obj_ref: *object_ref,
                    current_version: live.version(),
                }
            }
            Some(_) => UserInputError::ObjectNotFound {
                object_id,
                version: Some(version),
            },
            None => UserInputError::ObjectNotFound {
                object_id,
                version: None,
            },
        })
    }

    /// The balance in the accumulator `id` at or below `version`, at C, or 0 if it has none.
    fn account_amount(&self, id: &AccumulatorObjId, version: Option<SequenceNumber>) -> u128 {
        match AccumulatorValue::load_by_id::<U128>(self, version, *id) {
            Ok(value) => value.map_or(0, |value| value.value),
            // Accumulator IDs are derived from an owner and a type, so another kind of object
            // cannot sit at one.
            Err(error) => {
                self.inner.inconsistent(format!(
                    "the accumulator {} cannot be read as a balance: {error}",
                    id.inner()
                ));
                0
            }
        }
    }
}

/// `object`, read as the package `id`. A fullnode returns the same error for a Move object.
/// `read`, bounded by `read_timeout` and by `until`, as [`SnapshotStore::prefetch`] reads. A read
/// that would start at or after `until` is not started.
pub(super) async fn read_until<T>(
    read: impl Future<Output = Result<T, RpcError>>,
    read_timeout: Duration,
    until: Instant,
) -> Result<T, String> {
    let now = Instant::now();
    // `timeout_at` polls the read once before it checks its deadline, which would start a read
    // after `until`.
    if now >= until {
        return Err("the prefetch ran out of time before the read".to_string());
    }
    match tokio::time::timeout_at((now + read_timeout).min(until), read).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("the read timed out".to_string()),
    }
}

fn as_package(id: ObjectID, object: Object) -> SuiResult<PackageObject> {
    if !object.is_package() {
        return Err(UserInputError::MoveObjectAsPackage { object_id: id }.into());
    }
    Ok(PackageObject::new(object))
}

impl ObjectStore for BlockingSnapshot<'_> {
    fn get_object(&self, object_id: &ObjectID) -> Option<Object> {
        self.latest(*object_id).ok().flatten()
    }

    fn get_object_by_key(&self, object_id: &ObjectID, version: SequenceNumber) -> Option<Object> {
        self.at_version(*object_id, version).ok().flatten()
    }
}

impl BackingPackageStore for BlockingSnapshot<'_> {
    fn get_package_object(&self, package_id: &ObjectID) -> SuiResult<Option<PackageObject>> {
        let Ok(Some(object)) = self.package(*package_id) else {
            return Ok(None);
        };
        as_package(*package_id, object).map(Some)
    }
}

impl RuntimeObjectResolver for BlockingSnapshot<'_> {
    fn read_child_object(
        &self,
        parent: &ObjectID,
        child: &ObjectID,
        child_version_upper_bound: SequenceNumber,
    ) -> SuiResult<Option<Object>> {
        let Ok(Some(object)) = self.at_or_below(*child, child_version_upper_bound) else {
            return Ok(None);
        };
        // A fullnode returns this error too, for the same check on the same data.
        if object.owner != Owner::ObjectOwner((*parent).into()) {
            return Err(SuiErrorKind::InvalidChildObjectAccess {
                object: *child,
                given_parent: *parent,
                actual_owner: object.owner.clone(),
            }
            .into());
        }
        Ok(Some(object))
    }

    fn get_object_received_at_version(
        &self,
        owner: &ObjectID,
        receiving_object_id: &ObjectID,
        receive_object_at_version: SequenceNumber,
        _epoch_id: EpochId,
    ) -> SuiResult<Option<Object>> {
        // An object received earlier has moved past the version it was received at.
        let Ok(Some(object)) = self.current_at(*receiving_object_id, receive_object_at_version)
        else {
            return Ok(None);
        };
        // Access by another owner must look the same as a missing object.
        if object.owner != Owner::AddressOwner((*owner).into()) {
            return Ok(None);
        }
        Ok(Some(object))
    }
}

impl ParentSync for BlockingSnapshot<'_> {
    fn get_latest_parent_entry_ref_deprecated(&self, object_id: ObjectID) -> Option<ObjectRef> {
        self.latest_ref_or_tombstone(object_id).ok().flatten()
    }
}

impl SimulationInputLoader for BlockingSnapshot<'_> {
    fn read_objects_for_simulation(
        &self,
        _transaction_digest: &TransactionDigest,
        input_object_kinds: &[InputObjectKind],
        receiving_object_refs: &[ObjectRef],
        _epoch_id: EpochId,
    ) -> SuiResult<(InputObjects, ReceivingObjects)> {
        self.read_inputs(input_object_kinds, receiving_object_refs)
    }
}

impl AccountFundsRead for BlockingSnapshot<'_> {
    fn get_latest_account_amount(&self, account_id: &AccumulatorObjId) -> u128 {
        self.account_amount(account_id, None)
    }

    fn get_consistent_latest_account_amount_and_version(
        &self,
        account_id: &AccumulatorObjId,
    ) -> (u128, SequenceNumber) {
        let root_version = match self.latest(SUI_ACCUMULATOR_ROOT_OBJECT_ID) {
            Ok(Some(root)) => root.version(),
            Ok(None) => {
                self.inner.inconsistent(format!(
                    "the accumulator root does not exist at checkpoint {}",
                    self.inner.checkpoint
                ));
                return (0, SequenceNumber::MIN);
            }
            Err(Poisoned) => return (0, SequenceNumber::MIN),
        };
        (
            self.account_amount(account_id, Some(root_version)),
            root_version,
        )
    }

    fn get_account_amount_at_version(
        &self,
        account_id: &AccumulatorObjId,
        version: SequenceNumber,
    ) -> u128 {
        self.account_amount(account_id, Some(version))
    }
}
