// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Tests of the simulation snapshot's reads against a mock BigTable.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

use move_binary_format::file_format::basic_test_module;
use move_core_types::account_address::AccountAddress;
use sui_core::accumulators::funds_read::AccountFundsRead;
use sui_core::transaction_simulation::SimulationInputLoader;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use sui_kvstore::ObjectStatus;
use sui_kvstore::tables::objects;
use sui_kvstore::tables::objects::ObjectRow;
use sui_kvstore::tables::objects_v2;
use sui_kvstore::testing::MockBigtableServer;
use sui_protocol_config::ProtocolConfig;
use sui_rpc_api::RpcError;
use sui_types::SUI_ACCUMULATOR_ROOT_OBJECT_ID;
use sui_types::SUI_FRAMEWORK_PACKAGE_ID;
use sui_types::accumulator_root::AccumulatorObjId;
use sui_types::accumulator_root::AccumulatorValue;
use sui_types::balance::Balance;
use sui_types::base_types::ObjectID;
use sui_types::base_types::ObjectRef;
use sui_types::base_types::SequenceNumber;
use sui_types::base_types::SuiAddress;
use sui_types::digests::ObjectDigest;
use sui_types::digests::TransactionDigest;
use sui_types::error::SuiError;
use sui_types::error::SuiErrorKind;
use sui_types::error::UserInputError;
use sui_types::gas_coin::GAS;
use sui_types::object::Object;
use sui_types::object::Owner;
use sui_types::storage::BackingPackageStore;
use sui_types::storage::ObjectKey;
use sui_types::storage::ObjectStore;
use sui_types::storage::ParentSync;
use sui_types::storage::RuntimeObjectResolver;
use sui_types::transaction::InputObjectKind;
use sui_types::transaction::SharedObjectMutability;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::package_cache::PackageCache;
use super::snapshot::BlockingSnapshot;
use super::snapshot::ReadLimits;
use super::snapshot::RequestCounts;
use super::snapshot::SnapshotStore;
use super::snapshot::read_until;
use crate::bigtable_client::BigTableClient;
use crate::bigtable_client::Metrics;
use crate::bigtable_client::stage;
use crate::v2::test_utils::checkpoint_cell_timestamp_micros;
use crate::v2::test_utils::insert_history;
use crate::version_cache::VersionCache;

/// The checkpoint of most tests' snapshots.
const CHECKPOINT: u64 = 10;

/// The method the tests' BigTable client reads for.
const METHOD: &str = "simulate_transaction";

pub(super) struct Fixture {
    pub(super) mock: MockBigtableServer,
    server: JoinHandle<()>,
    client: sui_kvstore::BigTableClient,
    metrics: Arc<Metrics>,
    packages: Arc<PackageCache>,
    versions: Option<Arc<VersionCache>>,
}

impl Fixture {
    pub(super) async fn new() -> Self {
        let mock = MockBigtableServer::new();
        let (addr, server) = mock.start().await.expect("start mock BigTable");
        let client = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .expect("connect to mock BigTable");
        let (metrics, _registry) = Metrics::for_testing();
        Self {
            mock,
            server,
            client,
            metrics,
            packages: Arc::new(PackageCache::new(1 << 20)),
            versions: None,
        }
    }

    /// [`Self::new`], whose requests share a BigTable read cache, on a replica whose pipelines
    /// have all written through checkpoint 20.
    async fn with_read_cache() -> Self {
        let mut fixture = Self::new().await;
        fixture.client = fixture
            .client
            .clone()
            .with_read_cache(64 << 20)
            .with_cache_progress(|_| {
                Some(CommitterWatermark {
                    checkpoint_hi_inclusive: 20,
                    ..Default::default()
                })
            });
        fixture
    }

    fn enable_version_cache(&mut self) -> Arc<VersionCache> {
        let cache = Arc::new(VersionCache::new(64 << 10, &prometheus::Registry::new()));
        cache.reset(Some(CHECKPOINT));
        self.versions = Some(cache.clone());
        cache
    }

    /// A snapshot at [`CHECKPOINT`] for a new request, which shares the process's package cache.
    pub(super) fn store(&self) -> SnapshotStore {
        self.store_at(CHECKPOINT)
    }

    fn store_at(&self, checkpoint: u64) -> SnapshotStore {
        self.store_with(
            checkpoint,
            ReadLimits {
                read_timeout: Duration::from_secs(10),
                deadline: Instant::now() + Duration::from_secs(30),
            },
        )
    }

    fn store_with(&self, checkpoint: u64, limits: ReadLimits) -> SnapshotStore {
        // As the server builds a request's client.
        let client = self.client.clone().with_point_read_bound(checkpoint);
        SnapshotStore::new(
            BigTableClient::new(client, 4, self.metrics.clone(), METHOD)
                .with_version_cache(self.versions.clone()),
            checkpoint,
            self.packages.clone(),
            limits,
        )
    }

    /// Run `f` against a new request's snapshot.
    async fn read<R: Send + 'static>(
        &self,
        f: impl FnOnce(&BlockingSnapshot<'_>) -> R + Send + 'static,
    ) -> Result<R, RpcError> {
        self.store().run_blocking(f).await
    }

    /// The tables of the `ReadRows` calls since the last call to this method.
    pub(super) async fn tables_read(&self) -> Vec<String> {
        let calls = self.mock.read_rows_calls().await;
        self.mock.clear_read_rows_calls().await;
        calls.into_iter().map(|call| call.table).collect()
    }

    /// Check all physical reads, including that no separate index or payload read was issued.
    async fn assert_latest_scans(&self, checkpoint: u64, expected: usize) {
        let calls = self.mock.read_rows_calls().await;
        self.mock.clear_read_rows_calls().await;
        assert_eq!(calls.len(), expected, "checkpoint {checkpoint}: {calls:?}");
        for call in calls {
            assert_eq!(call.table, objects_v2::NAME);
            // The mock expands a range into its matching keys in `row_keys`.
            assert_eq!(call.row_ranges.len(), 1);
            assert_eq!(call.rows_limit, 1);
            assert!(!call.values_stripped && call.values_stripped_in.is_empty());
            assert_eq!(
                call.timestamp_range_micros,
                Some((0, checkpoint_cell_timestamp_micros(checkpoint + 1)))
            );
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Run `f` against `store`, which a read in `f` poisons, and return what `f` returned, which
/// `run_blocking` discards, with the error the request fails with. A panic in `f` fails the test
/// rather than pass as the read's failure.
async fn run_poisoned<R: Send + 'static>(
    store: SnapshotStore,
    f: impl FnOnce(&BlockingSnapshot<'_>) -> R + Send + 'static,
) -> (R, RpcError) {
    let (sender, receiver) = mpsc::channel();
    let error = store
        .run_blocking(move |snapshot| sender.send(f(snapshot)).expect("send the closure's result"))
        .await
        .expect_err("a read fails");
    let returned = receiver
        .try_recv()
        .expect("the closure returns rather than panics");
    (returned, error)
}

/// An end for a prefetch that no test reaches.
pub(super) fn later() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn version(version: u64) -> SequenceNumber {
    SequenceNumber::from_u64(version)
}

/// An object at `id` and `version`, owned by `owner`.
fn object(id: ObjectID, at: u64, owner: Owner) -> Object {
    Object::with_id_owner_version_for_testing(id, version(at), owner)
}

/// `object`, at version `at` instead.
fn with_version(object: Object, at: u64) -> Object {
    let mut inner = object.into_inner();
    let move_object = inner.data.try_as_move_mut().expect("a Move object");
    let at = version(at);
    match at.cmp(&move_object.version()) {
        std::cmp::Ordering::Greater => move_object.increment_version_to(at),
        std::cmp::Ordering::Less => move_object.decrement_version_to(at),
        std::cmp::Ordering::Equal => {}
    }
    inner.into()
}

/// Write `object` as the version of its ID at the end of `checkpoint`.
pub(super) async fn insert_live(mock: &MockBigtableServer, checkpoint: u64, object: &Object) {
    mock.insert_row_at(
        objects_v2::NAME,
        objects_v2::encode_key(&ObjectKey(object.id(), object.version())),
        objects::encode(object).expect("encode the object"),
        checkpoint_cell_timestamp_micros(checkpoint),
    )
    .await;
}

/// Write malformed object contents at version `at` in checkpoint 1.
pub(super) async fn insert_undecodable_row(mock: &MockBigtableServer, id: ObjectID, at: u64) {
    mock.insert_row_at(
        objects_v2::NAME,
        objects_v2::encode_key(&ObjectKey(id, version(at))),
        [(objects::col::OBJECT, vec![1u8, 2].into())],
        checkpoint_cell_timestamp_micros(1),
    )
    .await;
}

/// A package at `id`, at `at`, whose module `DUMMY` names `id` as its address.
fn package(id: ObjectID, at: u64) -> Object {
    let mut module = basic_test_module();
    module.address_identifiers[0] = AccountAddress::from(id);
    if sui_types::is_system_package(id) {
        return Object::new_system_package(
            &[module],
            version(at),
            vec![],
            TransactionDigest::genesis_marker(),
        );
    }
    assert_eq!(at, 1, "a user package has one version");
    Object::new_package(
        &[module],
        TransactionDigest::genesis_marker(),
        &ProtocolConfig::get_for_max_version_UNSAFE(),
        [],
    )
    .expect("build the package")
}

fn sui_balance_type() -> sui_types::TypeTag {
    Balance::type_tag(GAS::type_tag())
}

/// `owner`'s SUI balance accumulator holding `balance`, at `at`.
fn sui_balance(owner: SuiAddress, balance: u64, at: u64) -> Object {
    with_version(
        AccumulatorValue::create_for_testing(owner, sui_balance_type(), balance),
        at,
    )
}

fn sui_balance_id(owner: SuiAddress) -> AccumulatorObjId {
    AccumulatorValue::get_field_id(owner, &sui_balance_type()).expect("derive the balance ID")
}

fn user_input_error(error: SuiError) -> UserInputError {
    match error.into_inner() {
        SuiErrorKind::UserInputError { error } => error,
        other => panic!("expected a user input error, got {other:?}"),
    }
}

fn owned_input(object_ref: ObjectRef) -> InputObjectKind {
    InputObjectKind::ImmOrOwnedMoveObject(object_ref)
}

/// The errors `read_objects_for_simulation` returns for each of `cases`, a list of inputs.
fn input_errors(
    snapshot: &BlockingSnapshot<'_>,
    cases: Vec<Vec<InputObjectKind>>,
) -> Vec<UserInputError> {
    cases
        .into_iter()
        .map(|kinds| {
            snapshot
                .read_objects_for_simulation(&TransactionDigest::random(), &kinds, &[], 0)
                .map(|_| ())
                .expect_err("an input that cannot be read")
        })
        .map(user_input_error)
        .collect()
}

#[tokio::test]
async fn latest_reads_are_the_version_at_the_checkpoint() {
    let fixture = Fixture::new().await;
    let changed = ObjectID::random();
    insert_history(
        &fixture.mock,
        changed,
        &[
            (1, 1, ObjectStatus::Live),
            (CHECKPOINT, 3, ObjectStatus::Live),
            (CHECKPOINT + 1, 4, ObjectStatus::Live),
        ],
    )
    .await;
    let created_later = ObjectID::random();
    insert_history(
        &fixture.mock,
        created_later,
        &[(CHECKPOINT + 1, 1, ObjectStatus::Live)],
    )
    .await;

    let (latest, later) = fixture
        .read(move |snapshot| {
            (
                snapshot.get_object(&changed).map(|object| object.version()),
                snapshot.get_object(&created_later),
            )
        })
        .await
        .unwrap();

    assert_eq!(latest, Some(version(3)));
    assert!(later.is_none());
}

#[tokio::test]
async fn reads_by_version_see_versions_up_to_the_one_at_the_checkpoint() {
    let fixture = Fixture::new().await;
    let id = ObjectID::random();
    insert_history(
        &fixture.mock,
        id,
        &[
            (1, 1, ObjectStatus::Live),
            (5, 3, ObjectStatus::Live),
            (CHECKPOINT + 1, 4, ObjectStatus::Live),
        ],
    )
    .await;

    let found = fixture
        .read(move |snapshot| {
            [1, 2, 3, 4].map(|at| {
                snapshot
                    .get_object_by_key(&id, version(at))
                    .map(|object| object.version().value())
            })
        })
        .await
        .unwrap();

    // Version 2 never existed, and version 4 was written after the checkpoint.
    assert_eq!(found, [Some(1), None, Some(3), None]);
}

#[tokio::test]
async fn a_removal_at_or_below_the_checkpoint_hides_the_object() {
    let fixture = Fixture::new().await;
    let deleted = ObjectID::random();
    insert_history(
        &fixture.mock,
        deleted,
        &[(1, 1, ObjectStatus::Live), (5, 2, ObjectStatus::Deleted)],
    )
    .await;
    let wrapped = ObjectID::random();
    insert_history(
        &fixture.mock,
        wrapped,
        &[
            (1, 1, ObjectStatus::Live),
            (CHECKPOINT, 2, ObjectStatus::Wrapped),
            (CHECKPOINT + 1, 3, ObjectStatus::Live),
        ],
    )
    .await;

    let (latest, by_version, refs) = fixture
        .read(move |snapshot| {
            (
                [deleted, wrapped].map(|id| snapshot.get_object(&id)),
                [(deleted, 1), (deleted, 2), (wrapped, 2)]
                    .map(|(id, at)| snapshot.get_object_by_key(&id, version(at)).is_some()),
                [deleted, wrapped].map(|id| snapshot.get_latest_parent_entry_ref_deprecated(id)),
            )
        })
        .await
        .unwrap();

    assert!(latest.iter().all(Option::is_none));
    // An older version stays readable by its version, as on a fullnode.
    assert_eq!(by_version, [true, false, false]);
    assert_eq!(
        refs,
        [
            Some((deleted, version(2), ObjectDigest::OBJECT_DIGEST_DELETED)),
            Some((wrapped, version(2), ObjectDigest::OBJECT_DIGEST_WRAPPED)),
        ]
    );
}

#[tokio::test]
async fn parent_refs_name_the_live_version_at_the_checkpoint() {
    let fixture = Fixture::new().await;
    let live = object(ObjectID::random(), 2, Owner::AddressOwner(SuiAddress::ZERO));
    insert_live(&fixture.mock, 3, &live).await;
    insert_live(
        &fixture.mock,
        CHECKPOINT + 1,
        &with_version(live.clone(), 5),
    )
    .await;
    let id = live.id();

    let found = fixture
        .read(move |snapshot| snapshot.get_latest_parent_entry_ref_deprecated(id))
        .await
        .unwrap();

    assert_eq!(found, Some(live.compute_object_reference()));
}

#[tokio::test]
async fn child_reads_are_bounded_by_the_version_at_the_checkpoint() {
    let fixture = Fixture::new().await;
    let parent = ObjectID::random();
    let owner = Owner::ObjectOwner(parent.into());
    let child = object(ObjectID::random(), 1, owner.clone());
    insert_live(&fixture.mock, 1, &child).await;
    insert_live(&fixture.mock, 4, &with_version(child.clone(), 3)).await;
    insert_live(
        &fixture.mock,
        CHECKPOINT + 1,
        &with_version(child.clone(), 6),
    )
    .await;
    let removed = ObjectID::random();
    insert_live(&fixture.mock, 1, &object(removed, 1, owner.clone())).await;
    insert_history(
        &fixture.mock,
        removed,
        &[(CHECKPOINT, 2, ObjectStatus::Wrapped)],
    )
    .await;
    // Wrapped at version 2, and unwrapped again at version 3.
    let unwrapped = object(ObjectID::random(), 1, owner.clone());
    insert_live(&fixture.mock, 1, &unwrapped).await;
    insert_history(
        &fixture.mock,
        unwrapped.id(),
        &[(2, 2, ObjectStatus::Wrapped)],
    )
    .await;
    insert_live(&fixture.mock, 3, &with_version(unwrapped.clone(), 3)).await;
    let (child_id, unwrapped_id) = (child.id(), unwrapped.id());

    let (found, removed_found, unwrapped_found) = fixture
        .read(move |snapshot| {
            let read = |id: ObjectID, bound: u64| {
                snapshot
                    .read_child_object(&parent, &id, version(bound))
                    .expect("read the child")
                    .map(|object| object.version().value())
            };
            (
                [0, 1, 2, 3, 5, 6, u64::MAX].map(|bound| read(child_id, bound)),
                read(removed, u64::MAX),
                [1, 2, u64::MAX].map(|bound| read(unwrapped_id, bound)),
            )
        })
        .await
        .unwrap();

    // The child's version at the checkpoint is 3, so no bound reaches version 6.
    assert_eq!(
        found,
        [None, Some(1), Some(1), Some(3), Some(3), Some(3), Some(3)]
    );
    assert!(removed_found.is_none());
    // The newest row at or below version 2 is the tombstone at version 2.
    assert_eq!(unwrapped_found, [Some(1), None, Some(3)]);
}

#[tokio::test]
async fn a_child_of_another_parent_is_an_invalid_access() {
    let fixture = Fixture::new().await;
    let parent = ObjectID::random();
    let child = object(ObjectID::random(), 1, Owner::ObjectOwner(parent.into()));
    insert_live(&fixture.mock, 1, &child).await;
    let other_parent = ObjectID::random();
    let child_id = child.id();

    let error = fixture
        .read(move |snapshot| {
            snapshot
                .read_child_object(&other_parent, &child_id, SequenceNumber::MAX)
                .expect_err("another parent's child")
        })
        .await
        .unwrap();

    assert!(
        matches!(
            error.as_inner(),
            SuiErrorKind::InvalidChildObjectAccess { object, given_parent, .. }
                if *object == child_id && *given_parent == other_parent
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn received_objects_are_the_receivers_and_at_their_version_at_the_checkpoint() {
    let fixture = Fixture::new().await;
    let receiver = ObjectID::random();
    let sent = object(ObjectID::random(), 1, Owner::AddressOwner(receiver.into()));
    insert_live(&fixture.mock, 1, &sent).await;
    insert_live(&fixture.mock, 3, &with_version(sent.clone(), 2)).await;
    insert_live(
        &fixture.mock,
        CHECKPOINT + 1,
        &with_version(sent.clone(), 4),
    )
    .await;
    let other = ObjectID::random();
    let sent_id = sent.id();

    let found = fixture
        .read(move |snapshot| {
            [(receiver, 1), (receiver, 2), (other, 2), (receiver, 4)].map(|(owner, at)| {
                snapshot
                    .get_object_received_at_version(&owner, &sent_id, version(at), 0)
                    .expect("read the received object")
                    .is_some()
            })
        })
        .await
        .unwrap();

    // Version 1 has been superseded, so a transaction cannot receive it.
    assert_eq!(found, [false, true, false, false]);
}

#[tokio::test]
async fn system_packages_are_read_at_their_version_at_the_checkpoint() {
    let fixture = Fixture::new().await;
    let framework = SUI_FRAMEWORK_PACKAGE_ID;
    insert_live(&fixture.mock, 0, &package(framework, 1)).await;
    insert_live(&fixture.mock, 3, &package(framework, 2)).await;
    insert_live(&fixture.mock, CHECKPOINT + 1, &package(framework, 3)).await;

    // The immutable user-package cache cannot serve an in-place upgrade.
    for (checkpoint, expected) in [(CHECKPOINT + 1, 3), (CHECKPOINT, 2), (CHECKPOINT, 2)] {
        let found = fixture
            .store_at(checkpoint)
            .run_blocking(move |snapshot| {
                snapshot
                    .get_package_object(&framework)
                    .expect("read the framework")
                    .map(|package| package.object().version())
            })
            .await
            .unwrap();
        assert_eq!(found, Some(version(expected)), "at {checkpoint}");
        fixture.assert_latest_scans(checkpoint, 1).await;
    }
}

#[tokio::test]
async fn user_packages_are_cached_for_requests_that_see_them() {
    let fixture = Fixture::new().await;
    let published = ObjectID::random();
    insert_live(&fixture.mock, 1, &package(published, 1)).await;
    let published_later = ObjectID::random();
    insert_live(&fixture.mock, CHECKPOINT + 1, &package(published_later, 1)).await;

    // A cached package serves requests at or above the checkpoint it was found at, and a request
    // below it reads the package at its own checkpoint.
    for (checkpoint, expected, scans) in [
        (CHECKPOINT, [true, false], 2),
        (CHECKPOINT, [true, false], 1),
        (CHECKPOINT + 1, [true, true], 1),
        (CHECKPOINT, [true, false], 1),
        (CHECKPOINT + 2, [true, true], 0),
    ] {
        let found = fixture
            .store_at(checkpoint)
            .run_blocking(move |snapshot| {
                [published, published_later].map(|id| {
                    snapshot
                        .get_package_object(&id)
                        .expect("read the package")
                        .is_some()
                })
            })
            .await
            .unwrap();
        assert_eq!(found, expected, "at {checkpoint}");
        fixture.assert_latest_scans(checkpoint, scans).await;
    }
}

#[tokio::test]
async fn a_move_object_is_not_a_package() {
    let fixture = Fixture::new().await;
    let plain = object(ObjectID::random(), 1, Owner::Immutable);
    insert_live(&fixture.mock, 1, &plain).await;
    let id = plain.id();

    let (from_store, from_inputs) = fixture
        .read(move |snapshot| {
            (
                snapshot.get_package_object(&id).expect_err("a Move object"),
                input_errors(snapshot, vec![vec![InputObjectKind::MovePackage(id)]]),
            )
        })
        .await
        .unwrap();

    let expected = UserInputError::MoveObjectAsPackage { object_id: id };
    assert_eq!(user_input_error(from_store), expected);
    assert_eq!(from_inputs, [expected]);
}

#[tokio::test]
async fn inputs_are_read_at_the_checkpoint() {
    let fixture = Fixture::new().await;
    let package_object = package(ObjectID::random(), 1);
    insert_live(&fixture.mock, 1, &package_object).await;
    let shared = object(
        ObjectID::random(),
        4,
        Owner::Shared {
            initial_shared_version: version(2),
        },
    );
    insert_live(&fixture.mock, 2, &with_version(shared.clone(), 2)).await;
    insert_live(&fixture.mock, 5, &shared).await;
    insert_live(
        &fixture.mock,
        CHECKPOINT + 1,
        &with_version(shared.clone(), 7),
    )
    .await;
    let owned = object(ObjectID::random(), 3, Owner::AddressOwner(SuiAddress::ZERO));
    insert_live(&fixture.mock, 1, &owned).await;
    let received = object(ObjectID::random(), 2, Owner::AddressOwner(SuiAddress::ZERO));
    insert_live(&fixture.mock, 1, &received).await;
    let kinds = vec![
        InputObjectKind::SharedMoveObject {
            id: shared.id(),
            initial_shared_version: version(2),
            mutability: SharedObjectMutability::Mutable,
        },
        owned_input(owned.compute_object_reference()),
        InputObjectKind::MovePackage(package_object.id()),
    ];
    // Input loading supplies the current object even for a stale receiving reference.
    // The later transaction checks reject the mismatch; VM receipt requires an exact version.
    let receiving_refs = vec![(received.id(), version(1), received.digest())];

    let (inputs, receiving) = fixture
        .read(move |snapshot| {
            let (inputs, receiving) = snapshot
                .read_objects_for_simulation(
                    &TransactionDigest::random(),
                    &kinds,
                    &receiving_refs,
                    0,
                )
                .expect("read the inputs");
            let refs = |objects: Vec<&Object>| {
                objects
                    .into_iter()
                    .map(|object| object.compute_object_reference())
                    .collect::<Vec<_>>()
            };
            (
                refs(inputs.iter_objects().collect()),
                refs(receiving.iter_objects().collect()),
            )
        })
        .await
        .unwrap();

    assert_eq!(
        inputs,
        [
            shared.compute_object_reference(),
            owned.compute_object_reference(),
            package_object.compute_object_reference(),
        ]
    );
    assert_eq!(receiving, [received.compute_object_reference()]);
}

#[tokio::test]
async fn missing_and_spent_inputs_fail_as_validators_refuse_them() {
    let fixture = Fixture::new().await;
    // Version 3 is live at the checkpoint, after version 1, and version 5 is written after it.
    let owned = object(ObjectID::random(), 1, Owner::AddressOwner(SuiAddress::ZERO));
    insert_live(&fixture.mock, 1, &owned).await;
    insert_live(&fixture.mock, 2, &with_version(owned.clone(), 3)).await;
    insert_live(
        &fixture.mock,
        CHECKPOINT + 1,
        &with_version(owned.clone(), 5),
    )
    .await;
    let reshared = object(
        ObjectID::random(),
        6,
        Owner::Shared {
            initial_shared_version: version(6),
        },
    );
    insert_live(&fixture.mock, 1, &reshared).await;
    let never_written = ObjectID::random();
    let missing_package = ObjectID::random();
    let removed = ObjectID::random();
    insert_history(&fixture.mock, removed, &[(1, 2, ObjectStatus::Deleted)]).await;
    let (id, _, digest) = owned.compute_object_reference();
    let spent = (id, version(1), digest);
    let never_existed = (id, version(2), digest);
    let ahead = (id, version(4), digest);
    let cases = vec![
        vec![owned_input(spent)],
        vec![owned_input(never_existed)],
        vec![owned_input(ahead)],
        vec![owned_input((never_written, version(1), digest))],
        vec![owned_input((removed, version(1), digest))],
        vec![InputObjectKind::SharedMoveObject {
            id: reshared.id(),
            initial_shared_version: version(2),
            mutability: SharedObjectMutability::Immutable,
        }],
        // Packages and consensus objects are read before owned objects, as on a fullnode.
        vec![
            owned_input(ahead),
            InputObjectKind::MovePackage(missing_package),
        ],
    ];

    let errors = fixture
        .read(move |snapshot| input_errors(snapshot, cases))
        .await
        .unwrap();

    let unavailable = |provided_obj_ref| UserInputError::ObjectVersionUnavailableForConsumption {
        provided_obj_ref,
        current_version: version(3),
    };
    assert_eq!(
        errors,
        [
            unavailable(spent),
            unavailable(never_existed),
            UserInputError::ObjectNotFound {
                object_id: id,
                version: Some(version(4)),
            },
            UserInputError::ObjectNotFound {
                object_id: never_written,
                version: None,
            },
            UserInputError::ObjectNotFound {
                object_id: removed,
                version: None,
            },
            UserInputError::ObjectNotFound {
                object_id: reshared.id(),
                version: None,
            },
            UserInputError::DependentPackageNotFound {
                package_id: missing_package,
            },
        ]
    );
}

#[tokio::test]
async fn a_missing_receiving_object_is_not_found() {
    let fixture = Fixture::new().await;
    let id = ObjectID::random();
    insert_history(
        &fixture.mock,
        id,
        &[(CHECKPOINT + 1, 1, ObjectStatus::Live)],
    )
    .await;
    let object_ref = (id, version(1), ObjectDigest::random());

    let error = fixture
        .read(move |snapshot| {
            snapshot
                .read_objects_for_simulation(&TransactionDigest::random(), &[], &[object_ref], 0)
                .map(|_| ())
                .expect_err("a receiving object written after the checkpoint")
        })
        .await
        .unwrap();

    assert_eq!(
        user_input_error(error),
        UserInputError::ObjectNotFound {
            object_id: id,
            version: Some(version(1)),
        }
    );
}

#[tokio::test]
async fn balances_are_read_at_the_checkpoint() {
    let fixture = Fixture::new().await;
    let owner = SuiAddress::random_for_testing_only();
    insert_live(&fixture.mock, 1, &sui_balance(owner, 100, 2)).await;
    insert_live(&fixture.mock, 4, &sui_balance(owner, 150, 5)).await;
    insert_live(&fixture.mock, CHECKPOINT + 1, &sui_balance(owner, 300, 8)).await;
    let root = object(SUI_ACCUMULATOR_ROOT_OBJECT_ID, 6, Owner::Immutable);
    insert_live(&fixture.mock, 4, &root).await;
    let account = sui_balance_id(owner);
    let empty = sui_balance_id(SuiAddress::random_for_testing_only());

    let (latest, consistent, at_versions, empty_amount) = fixture
        .read(move |snapshot| {
            (
                snapshot.get_latest_account_amount(&account),
                snapshot.get_consistent_latest_account_amount_and_version(&account),
                [1, 2, 4, 5, 9]
                    .map(|at| snapshot.get_account_amount_at_version(&account, version(at))),
                snapshot.get_latest_account_amount(&empty),
            )
        })
        .await
        .unwrap();

    assert_eq!(latest, 150);
    assert_eq!(consistent, (150, version(6)));
    assert_eq!(at_versions, [0, 100, 100, 150, 150]);
    assert_eq!(empty_amount, 0);
}

#[tokio::test]
async fn a_failed_read_poisons_the_store_and_fails_the_request() {
    let fixture = Fixture::new().await;
    let broken = ObjectID::random();
    insert_undecodable_row(&fixture.mock, broken, 1).await;
    let healthy = ObjectID::random();
    insert_history(&fixture.mock, healthy, &[(1, 1, ObjectStatus::Live)]).await;
    let unread = ObjectID::random();
    insert_history(&fixture.mock, unread, &[(1, 1, ObjectStatus::Live)]).await;

    let store = fixture.store();
    let counts = store.counts();
    let (found, error) = run_poisoned(store, move |snapshot| {
        [healthy, broken, healthy, unread].map(|id| snapshot.get_object(&id).is_some())
    })
    .await;

    // After the failure, an object the request has read stays readable from its caches, and
    // nothing else is read.
    assert_eq!(found, [true, false, true, false]);
    fixture.assert_latest_scans(CHECKPOINT, 2).await;
    assert_eq!(error.code(), tonic::Code::Internal);
    let message = error.to_string();
    assert!(message.contains(&broken.to_string()), "{message}");
    assert_eq!(counts.failure(), Some("read_error"));
    assert!(counts.blocked() > Duration::ZERO);
    // Each look-up that no cache answers is a miss, also one that fails without a read.
    assert_eq!((counts.prefetch_misses(), counts.blocking()), (3, 2));
}

/// Each read path answers a failed read of its own as if the object did not exist, so that the
/// VM never sees a storage error, and the request fails with the read's error.
#[tokio::test]
async fn no_read_path_returns_a_failed_read_to_the_vm() {
    type Path = fn(&BlockingSnapshot<'_>, ObjectID) -> bool;
    let paths: [(&str, Path); 9] = [
        ("get_object", |snapshot, id| {
            snapshot.get_object(&id).is_none()
        }),
        ("get_object_by_key", |snapshot, id| {
            snapshot.get_object_by_key(&id, version(1)).is_none()
        }),
        ("get_package_object", |snapshot, id| {
            matches!(snapshot.get_package_object(&id), Ok(None))
        }),
        ("read_child_object", |snapshot, id| {
            matches!(
                snapshot.read_child_object(&ObjectID::ZERO, &id, SequenceNumber::MAX),
                Ok(None)
            )
        }),
        ("get_object_received_at_version", |snapshot, id| {
            matches!(
                snapshot.get_object_received_at_version(&ObjectID::ZERO, &id, version(1), 0),
                Ok(None)
            )
        }),
        ("get_latest_parent_entry_ref_deprecated", |snapshot, id| {
            snapshot
                .get_latest_parent_entry_ref_deprecated(id)
                .is_none()
        }),
        ("get_latest_account_amount", |snapshot, id| {
            snapshot.get_latest_account_amount(&AccumulatorObjId::new_unchecked(id)) == 0
        }),
        ("get_account_amount_at_version", |snapshot, id| {
            snapshot.get_account_amount_at_version(&AccumulatorObjId::new_unchecked(id), version(1))
                == 0
        }),
        ("read_objects_for_simulation", |snapshot, id| {
            snapshot
                .read_objects_for_simulation(
                    &TransactionDigest::random(),
                    &[InputObjectKind::MovePackage(id)],
                    &[],
                    0,
                )
                .is_err()
        }),
    ];
    let fixture = Fixture::new().await;
    let broken = ObjectID::random();
    insert_undecodable_row(&fixture.mock, broken, 1).await;

    for (name, path) in paths {
        let (absent, error) =
            run_poisoned(fixture.store(), move |snapshot| path(snapshot, broken)).await;
        assert!(absent, "{name}");
        assert_eq!(error.code(), tonic::Code::Internal, "{name}: {error}");
    }
}

#[tokio::test]
async fn a_balance_without_a_readable_accumulator_root_fails_the_request() {
    let fixture = Fixture::new().await;
    let account = sui_balance_id(SuiAddress::random_for_testing_only());

    // No accumulator root at the checkpoint.
    let store = fixture.store();
    let counts = store.counts();
    let (missing, missing_error) = run_poisoned(store, move |snapshot| {
        snapshot.get_consistent_latest_account_amount_and_version(&account)
    })
    .await;
    assert_eq!(counts.failure(), Some("inconsistent"));
    insert_undecodable_row(&fixture.mock, SUI_ACCUMULATOR_ROOT_OBJECT_ID, 1).await;
    let (unreadable, unreadable_error) = run_poisoned(fixture.store(), move |snapshot| {
        snapshot.get_consistent_latest_account_amount_and_version(&account)
    })
    .await;

    for (name, found, error) in [
        ("missing", missing, missing_error),
        ("unreadable", unreadable, unreadable_error),
    ] {
        assert_eq!(found, (0, SequenceNumber::MIN), "{name}");
        assert_eq!(error.code(), tonic::Code::Internal, "{name}: {error}");
        let message = error.to_string();
        assert!(
            message.contains(&SUI_ACCUMULATOR_ROOT_OBJECT_ID.to_string())
                || message.contains("accumulator root"),
            "{name}: {message}"
        );
    }
}

/// A broken historical row must fail the request even when the latest row is readable.
#[tokio::test]
async fn a_failed_row_read_poisons_the_store() {
    let fixture = Fixture::new().await;
    let latest = ObjectID::random();
    insert_undecodable_row(&fixture.mock, latest, 1).await;
    // The child's version at the checkpoint is readable, and the row below it is not.
    let parent = ObjectID::random();
    let child = object(ObjectID::random(), 3, Owner::ObjectOwner(parent.into()));
    insert_live(&fixture.mock, 2, &child).await;
    insert_undecodable_row(&fixture.mock, child.id(), 1).await;
    let child_id = child.id();

    let (latest_absent, latest_error) = run_poisoned(fixture.store(), move |snapshot| {
        snapshot.get_object(&latest).is_none()
    })
    .await;
    let (child_absent, child_error) = run_poisoned(fixture.store(), move |snapshot| {
        matches!(
            snapshot.read_child_object(&parent, &child_id, version(2)),
            Ok(None)
        )
    })
    .await;

    let (exact_absent, exact_error) = run_poisoned(fixture.store(), move |snapshot| {
        snapshot.get_object_by_key(&child_id, version(1)).is_none()
    })
    .await;

    for (name, absent, error, id) in [
        ("latest", latest_absent, latest_error, latest),
        ("child", child_absent, child_error, child_id),
        ("exact", exact_absent, exact_error, child_id),
    ] {
        assert!(absent, "{name}");
        assert_eq!(error.code(), tonic::Code::Internal, "{name}: {error}");
        assert!(
            error.to_string().contains(&id.to_string()),
            "{name}: {error}"
        );
    }
}

/// A Move object can decode even if its contents are too short to contain an ID.
#[tokio::test]
async fn a_truncated_historical_object_fails_the_read_without_panicking() {
    let fixture = Fixture::new().await;
    let id = ObjectID::random();
    insert_live(&fixture.mock, 2, &object(id, 2, Owner::Immutable)).await;
    let mut malformed = object(id, 1, Owner::Immutable).into_inner();
    malformed
        .data
        .try_as_move_mut()
        .unwrap()
        .set_contents_unsafe(Vec::new());
    fixture
        .mock
        .insert_row_at(
            objects_v2::NAME,
            objects_v2::encode_key(&ObjectKey(id, version(1))),
            objects::encode(&malformed.into()).unwrap(),
            checkpoint_cell_timestamp_micros(1),
        )
        .await;

    let store = fixture.store();
    let counts = store.counts();
    let (absent, error) = run_poisoned(store, move |snapshot| {
        snapshot.get_object_by_key(&id, version(1)).is_none()
    })
    .await;
    assert!(absent);
    assert_eq!(counts.failure(), Some("read_error"));
    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(error.to_string().contains(&id.to_string()), "{error}");
}

#[tokio::test]
async fn mismatched_object_contents_fail_prefetch_and_blocking_reads() {
    let mut fixture = Fixture::new().await;
    fixture.enable_version_cache();
    let id = ObjectID::random();
    for (wrong_id, wrong_version) in [(ObjectID::random(), 2), (id, 3)] {
        let wrong = object(wrong_id, wrong_version, Owner::Immutable);
        fixture
            .mock
            .insert_row_at(
                objects_v2::NAME,
                objects_v2::encode_key(&ObjectKey(id, version(2))),
                objects::encode(&wrong).unwrap(),
                checkpoint_cell_timestamp_micros(CHECKPOINT),
            )
            .await;
        let store = fixture.store();
        let counts = store.counts();
        assert!(store.prefetch([id], later()).await.is_empty());
        assert_eq!(counts.prefetch_failures(), 1);
        let (absent, error) =
            run_poisoned(store, move |snapshot| snapshot.get_object(&id).is_none()).await;
        assert!(absent);
        assert_eq!(counts.failure(), Some("read_error"));
        assert_eq!(error.code(), tonic::Code::Internal);
        assert!(error.to_string().contains(&id.to_string()), "{error}");
        fixture.assert_latest_scans(CHECKPOINT, 2).await;
    }
}

#[tokio::test]
async fn a_slow_read_times_out_as_unavailable() {
    let fixture = Fixture::new().await;
    let id = ObjectID::random();
    insert_history(&fixture.mock, id, &[(1, 1, ObjectStatus::Live)]).await;
    fixture
        .mock
        .set_read_rows_latency(Duration::from_secs(30))
        .await;
    let store = fixture.store_with(
        CHECKPOINT,
        ReadLimits {
            read_timeout: Duration::from_millis(100),
            deadline: Instant::now() + Duration::from_secs(60),
        },
    );

    let counts = store.counts();

    let started = Instant::now();
    let (absent, error) =
        run_poisoned(store, move |snapshot| snapshot.get_object(&id).is_none()).await;

    assert!(absent);
    assert_eq!(error.code(), tonic::Code::Unavailable, "{error}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(counts.failure(), Some("read_timeout"));
    // The read blocked the thread until it timed out.
    assert!(counts.blocked() >= Duration::from_millis(100));
}

/// A read in flight when the request ends at its deadline fails as `deadline`, whether the read's
/// own timer or the request's end stops it first.
#[tokio::test]
async fn a_request_that_ends_at_its_deadline_fails_its_read_as_deadline() {
    let fixture = Fixture::new().await;
    let id = ObjectID::random();
    insert_history(&fixture.mock, id, &[(1, 1, ObjectStatus::Live)]).await;
    fixture
        .mock
        .set_read_rows_latency(Duration::from_secs(30))
        .await;

    // The two end on the same timer tick, so each attempt may take either order.
    for attempt in 0..4 {
        let deadline = Instant::now() + Duration::from_millis(100);
        let store = fixture.store_with(
            CHECKPOINT,
            ReadLimits {
                read_timeout: Duration::from_secs(60),
                deadline,
            },
        );
        let counts = store.counts();
        let run = store.run_blocking(move |snapshot| snapshot.get_object(&id).is_none());
        // The service ends a request at its deadline in the same way.
        let _ = tokio::time::timeout_at(deadline, run).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while counts.failure().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the read fails");
        assert_eq!(counts.failure(), Some("deadline"), "attempt {attempt}");
    }
}

#[tokio::test]
async fn the_deadline_bounds_every_read() {
    let fixture = Fixture::new().await;
    let id = ObjectID::random();
    insert_history(&fixture.mock, id, &[(1, 1, ObjectStatus::Live)]).await;
    fixture
        .mock
        .set_read_rows_latency(Duration::from_secs(30))
        .await;
    let in_flight = fixture.store_with(
        CHECKPOINT,
        ReadLimits {
            read_timeout: Duration::from_secs(60),
            deadline: Instant::now() + Duration::from_millis(100),
        },
    );
    let passed = fixture.store_with(
        CHECKPOINT,
        ReadLimits {
            read_timeout: Duration::from_secs(60),
            deadline: Instant::now(),
        },
    );

    for (name, store) in [("in flight", in_flight), ("already passed", passed)] {
        let counts = store.counts();
        let (absent, error) =
            run_poisoned(store, move |snapshot| snapshot.get_object(&id).is_none()).await;
        assert!(absent, "{name}");
        assert_eq!(counts.failure(), Some("deadline"), "{name}");
        assert_eq!(
            error.code(),
            tonic::Code::DeadlineExceeded,
            "{name}: {error}"
        );
    }
    // A read that would start after the deadline never starts, not even to be dropped before it
    // reaches BigTable.
    let started = fixture
        .metrics
        .reads_started
        .with_label_values(&[METHOD, stage::OBJECTS_V2])
        .get();
    assert_eq!(started, 1);
    fixture.assert_latest_scans(CHECKPOINT, 1).await;
}

#[tokio::test]
async fn dropping_the_request_cancels_its_reads() {
    let fixture = Fixture::new().await;
    let first = ObjectID::random();
    let second = ObjectID::random();
    for id in [first, second] {
        insert_history(&fixture.mock, id, &[(1, 1, ObjectStatus::Live)]).await;
    }
    fixture
        .mock
        .set_read_rows_latency(Duration::from_secs(30))
        .await;
    let (sender, receiver) = mpsc::channel();

    let mut run = Box::pin(fixture.store().run_blocking(move |snapshot| {
        for id in [first, second] {
            sender
                .send(snapshot.get_object(&id).is_none())
                .expect("send a read's outcome");
        }
    }));
    let first_read_sent = async {
        while fixture.mock.read_rows_calls().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        _ = &mut run => panic!("the first read returned before the request was dropped"),
        () = first_read_sent => {}
    }
    drop(run);

    let outcomes = tokio::task::spawn_blocking(move || {
        [(); 2].map(|()| {
            receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the read ends once the request is dropped")
        })
    })
    .await
    .unwrap();
    assert_eq!(outcomes, [true, true]);
    fixture.assert_latest_scans(CHECKPOINT, 1).await;
}

/// A panic in the closure is not mistaken for a failed read: it resumes on the caller's task.
#[tokio::test]
async fn a_panic_in_the_closure_resumes_on_the_callers_task() {
    let fixture = Fixture::new().await;
    let store = fixture.store();

    let error = tokio::spawn(store.run_blocking(|_| panic!("the closure failed")))
        .await
        .expect_err("the caller's task panics");

    assert!(error.is_panic());
}

/// An answer that a failed read made absent can reach a check that panics in debug builds, so a
/// panic after a failed read reports the read.
#[tokio::test]
async fn a_panic_after_a_failed_read_reports_the_read() {
    let fixture = Fixture::new().await;
    let broken = ObjectID::random();
    insert_undecodable_row(&fixture.mock, broken, 1).await;

    let error = fixture
        .read(move |snapshot| {
            if snapshot.get_object(&broken).is_none() {
                panic!("an invariant that the absent object broke");
            }
        })
        .await
        .expect_err("a failed read");

    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(error.to_string().contains(&broken.to_string()), "{error}");
}

/// Read the live contents and the reference the VM sees, including a tombstone's digest.
async fn snapshot_answer(
    store: SnapshotStore,
    id: ObjectID,
    prefetch: bool,
) -> (Option<Object>, Option<ObjectRef>) {
    let counts = store.counts();
    let prefetched = if prefetch {
        store.prefetch([id], later()).await.pop()
    } else {
        None
    };
    let answer = store
        .run_blocking(move |snapshot| {
            (
                snapshot.get_object(&id),
                snapshot.get_latest_parent_entry_ref_deprecated(id),
            )
        })
        .await
        .unwrap();
    if prefetch {
        assert_eq!(prefetched, answer.0);
        assert_eq!(counts.prefetch_hits(), 1);
        assert_eq!(counts.blocking(), 0);
    } else {
        assert_eq!(counts.blocking(), 1);
    }
    answer
}

#[tokio::test]
async fn simulation_intervals_match_the_ordinary_typed_scan_at_each_bound() {
    let mut fixture = Fixture::with_read_cache().await;
    let cache = fixture.enable_version_cache();
    let id = ObjectID::from_single_byte(100);
    insert_history(
        &fixture.mock,
        id,
        &[
            (11, 7, ObjectStatus::Live),
            (12, 8, ObjectStatus::Wrapped),
            (13, 9, ObjectStatus::Live),
            (14, 10, ObjectStatus::Deleted),
            (15, 11, ObjectStatus::Live),
            (18, 12, ObjectStatus::Wrapped),
            (20, 13, ObjectStatus::Live),
        ],
    )
    .await;
    let mut ordinary = fixture.client.clone().with_read_cache(0);
    let mut high = CHECKPOINT;
    for checkpoint in [10, 11, 12, 13, 14, 15, 16, 18, 20] {
        let expected = match ordinary
            .get_newest_object_v2(id, SequenceNumber::MAX, Some(checkpoint), true)
            .await
            .unwrap()
        {
            None => (None, None),
            Some((version, row)) => {
                match ObjectRow::from_version_row(ObjectKey(id, version), row.row).unwrap() {
                    ObjectRow::Live(object) => {
                        let reference = object.compute_object_reference();
                        (Some(object), Some(reference))
                    }
                    ObjectRow::Tombstone(tombstone) => {
                        let digest = match tombstone.status {
                            ObjectStatus::Deleted => ObjectDigest::OBJECT_DIGEST_DELETED,
                            ObjectStatus::Wrapped => ObjectDigest::OBJECT_DIGEST_WRAPPED,
                            ObjectStatus::Live => panic!("invalid tombstone"),
                        };
                        (None, Some((id, version, digest)))
                    }
                }
            }
        };
        fixture.assert_latest_scans(checkpoint, 1).await;
        let pinned = fixture.store_at(checkpoint);
        if checkpoint > high {
            let through = if checkpoint == 18 { 20 } else { checkpoint };
            let changed = if checkpoint == 16 {
                &[][..]
            } else {
                id.as_ref()
            };
            cache.advance(high, through, changed).unwrap();
            high = through;
        }

        // Alternate which path fills. The batch (16,20] straddles 18, so neither
        // read at 18 may install a new open interval, even when both return a row.
        for (first, store) in [(true, pinned), (false, fixture.store_at(checkpoint))] {
            let prefetch = first == (checkpoint % 2 == 0);
            let permits = fixture
                .metrics
                .reads_started
                .with_label_values(&[METHOD, stage::OBJECTS_V2]);
            let before = permits.get();
            let result = snapshot_answer(store, id, prefetch).await;
            assert_eq!(permits.get(), before + 1, "one logical read, even on a hit");
            assert_eq!(
                result, expected,
                "checkpoint {checkpoint}, prefetch {prefetch}"
            );
            let must_scan = checkpoint == 18 || (first && checkpoint != 16);
            fixture
                .assert_latest_scans(checkpoint, usize::from(must_scan))
                .await;
        }
    }
}

/// A latest hit answers current reads and rejects stale inputs, but must not substitute the
/// current contents for an older exact version or a child's lower version bound.
#[tokio::test]
async fn cached_latest_preserves_historical_and_consumption_bounds() {
    let mut fixture = Fixture::with_read_cache().await;
    let cache = fixture.enable_version_cache();
    let parent = ObjectID::random();
    let owned = object(ObjectID::random(), 1, Owner::AddressOwner(parent.into()));
    let child = object(ObjectID::random(), 1, Owner::ObjectOwner(parent.into()));
    let current_owned = with_version(owned.clone(), 3);
    let current_child = with_version(child.clone(), 3);
    for (checkpoint, value) in [
        (1, &owned),
        (1, &child),
        (2, &current_owned),
        (2, &current_child),
    ] {
        insert_live(&fixture.mock, checkpoint, value).await;
    }
    let spent = owned.compute_object_reference();
    let owned_id = owned.id();
    let child_id = child.id();
    fixture
        .store()
        .prefetch([owned_id, child_id], later())
        .await;
    fixture.assert_latest_scans(CHECKPOINT, 2).await;
    cache.advance(CHECKPOINT, CHECKPOINT + 1, &[]).unwrap();

    let (errors, received, exact, children) = fixture
        .store_at(CHECKPOINT + 1)
        .run_blocking(move |snapshot| {
            let errors = input_errors(snapshot, vec![vec![owned_input(spent)]]);
            let received = snapshot
                .get_object_received_at_version(&parent, &owned_id, version(1), 0)
                .unwrap();
            let exact = [1, 3, 4].map(|at| snapshot.get_object_by_key(&owned_id, version(at)));
            let children = [2, 3].map(|bound| {
                snapshot
                    .read_child_object(&parent, &child_id, version(bound))
                    .unwrap()
            });
            (errors, received, exact, children)
        })
        .await
        .unwrap();

    assert_eq!(
        errors,
        [UserInputError::ObjectVersionUnavailableForConsumption {
            provided_obj_ref: spent,
            current_version: version(3)
        }]
    );
    assert!(received.is_none());
    assert_eq!(exact, [Some(owned), Some(current_owned), None]);
    assert_eq!(children, [Some(child), Some(current_child)]);
    let calls = fixture.mock.read_rows_calls().await;
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls.iter().all(|call| call.table == objects_v2::NAME));
    assert_eq!(calls[0].row_keys.len(), 1);
    assert_eq!(calls[0].timestamp_range_micros, None);
    assert_eq!(calls[1].rows_limit, 1);
    assert_eq!(
        calls[1].timestamp_range_micros,
        Some((0, checkpoint_cell_timestamp_micros(CHECKPOINT + 2)))
    );
}

#[tokio::test]
async fn delayed_negative_and_historical_snapshot_cannot_hide_creation() {
    for prefetch in [true, false] {
        let mut fixture = Fixture::with_read_cache().await;
        let cache = fixture.enable_version_cache();
        let id = ObjectID::from_single_byte(101);
        let created = object(id, 7, Owner::Immutable);
        insert_live(&fixture.mock, CHECKPOINT + 1, &created).await;

        let gate = fixture.mock.pause_next_read_rows(None).await;
        let historical = fixture.store();
        let pending = tokio::spawn(snapshot_answer(fixture.store(), id, prefetch));
        gate.wait_for_arrival().await;
        cache
            .advance(CHECKPOINT, CHECKPOINT + 1, id.as_ref())
            .unwrap();
        gate.release();
        assert_eq!(pending.await.unwrap(), (None, None));
        assert_eq!(
            snapshot_answer(historical, id, !prefetch).await,
            (None, None)
        );
        assert_eq!(
            snapshot_answer(fixture.store_at(CHECKPOINT + 1), id, !prefetch).await,
            (
                Some(created.clone()),
                Some(created.compute_object_reference())
            ),
        );
    }
}

#[tokio::test]
async fn cancelled_and_failed_reads_are_not_negative_fills() {
    let mut fixture = Fixture::new().await;
    fixture.enable_version_cache();
    let live = ObjectID::from_single_byte(102);
    let broken = ObjectID::from_single_byte(103);
    let expected = object(live, 1, Owner::Immutable);
    insert_live(&fixture.mock, 1, &expected).await;
    insert_undecodable_row(&fixture.mock, broken, 1).await;
    let gate = fixture.mock.pause_next_read_rows(None).await;
    let prefetch = tokio::spawn(snapshot_answer(fixture.store(), live, true));
    gate.wait_for_arrival().await;
    prefetch.abort();
    assert!(prefetch.await.unwrap_err().is_cancelled());
    gate.wait_for_drop().await;
    assert_eq!(
        snapshot_answer(fixture.store(), live, false).await,
        (
            Some(expected.clone()),
            Some(expected.compute_object_reference())
        )
    );
    fixture.assert_latest_scans(CHECKPOINT, 2).await;

    let store = fixture.store();
    assert!(store.prefetch([broken], later()).await.is_empty());
    assert_eq!(store.counts().prefetch_failures(), 1);
    let (_, error) = run_poisoned(fixture.store(), move |snapshot| {
        snapshot.get_object(&broken)
    })
    .await;
    assert_eq!(error.code(), tonic::Code::Internal);
    fixture.assert_latest_scans(CHECKPOINT, 2).await;
}

/// One scan per ID, including removed and absent objects, answers every subsequent latest read.
#[tokio::test]
async fn prefetched_objects_are_read_without_blocking() {
    let fixture = Fixture::new().await;
    let [live, updated, removed, missing] = [(); 4].map(|()| ObjectID::random());
    insert_history(&fixture.mock, live, &[(1, 1, ObjectStatus::Live)]).await;
    insert_history(
        &fixture.mock,
        updated,
        &[
            (1, 1, ObjectStatus::Live),
            (CHECKPOINT + 1, 2, ObjectStatus::Live),
        ],
    )
    .await;
    insert_history(
        &fixture.mock,
        removed,
        &[(1, 1, ObjectStatus::Live), (2, 2, ObjectStatus::Deleted)],
    )
    .await;
    let store = fixture.store();
    let reads = store.counts();
    let versions = |found: Vec<Object>| {
        let mut versions: Vec<_> = found
            .iter()
            .map(|object| (object.id(), object.version()))
            .collect();
        versions.sort();
        versions
    };

    let found = store
        .prefetch([live, updated, removed, missing, live], later())
        .await;

    let mut expected = vec![(live, version(1)), (updated, version(1))];
    expected.sort();
    assert_eq!(versions(found), expected);
    fixture.assert_latest_scans(CHECKPOINT, 4).await;
    assert_eq!((reads.prefetch(), reads.prefetch_failures()), (4, 0));
    let used = |reads: &RequestCounts| {
        (
            reads.prefetch_hits(),
            reads.prefetch_misses(),
            reads.prefetch_unused(),
        )
    };
    assert_eq!(used(&reads), (0, 0, 4));

    // A second prefetch of what the caches hold reads nothing.
    let found = store.prefetch([live, removed], later()).await;
    assert_eq!(versions(found), [(live, version(1))]);
    assert!(fixture.tables_read().await.is_empty());

    let read = store
        .run_blocking(move |snapshot| {
            [live, updated, removed, missing, live]
                .map(|id| snapshot.get_object(&id).map(|object| object.version()))
        })
        .await
        .unwrap();
    let one = Some(version(1));
    assert_eq!(read, [one, one, None, None, one]);
    assert_eq!(reads.blocking(), 0);
    assert_eq!(reads.blocked(), Duration::ZERO);
    assert!(fixture.tables_read().await.is_empty());
    // Each prefetched answer counts as a hit at its first lookup only.
    assert_eq!(used(&reads), (4, 0, 0));
}

/// A prefetch read that fails records nothing. The request reads the object again, and succeeds
/// if that read succeeds, or fails as it would have without the prefetch.
#[tokio::test]
async fn a_failed_prefetch_read_records_nothing() {
    let fixture = Fixture::new().await;
    let id = ObjectID::random();
    insert_history(&fixture.mock, id, &[(1, 1, ObjectStatus::Live)]).await;
    let broken = ObjectID::random();
    insert_undecodable_row(&fixture.mock, broken, 1).await;
    let limits = ReadLimits {
        read_timeout: Duration::from_millis(100),
        deadline: Instant::now() + Duration::from_secs(60),
    };

    fixture
        .mock
        .set_read_rows_latency(Duration::from_secs(30))
        .await;
    let slow = fixture.store_with(CHECKPOINT, limits);
    let reads = slow.counts();
    assert!(slow.prefetch([id], later()).await.is_empty());
    fixture.mock.set_read_rows_latency(Duration::ZERO).await;
    let found = slow
        .run_blocking(move |snapshot| snapshot.get_object(&id).is_some())
        .await
        .expect("the request reads the object again");
    assert!(found);
    assert_eq!(
        (
            reads.prefetch(),
            reads.prefetch_failures(),
            reads.blocking()
        ),
        (1, 1, 1)
    );
    assert_eq!((reads.prefetch_hits(), reads.prefetch_misses()), (0, 1));

    let broken_store = fixture.store_with(CHECKPOINT, limits);
    let broken_reads = broken_store.counts();
    assert!(broken_store.prefetch([broken], later()).await.is_empty());
    assert_eq!(broken_reads.prefetch_failures(), 1);
    let (absent, error) = run_poisoned(broken_store, move |snapshot| {
        snapshot.get_object(&broken).is_none()
    })
    .await;
    assert!(absent);
    assert_eq!(error.code(), tonic::Code::Internal, "{error}");
    assert!(error.to_string().contains(&broken.to_string()), "{error}");
}

/// A cached user package needs no read. A system package needs its snapshot scan. The request
/// then reads either package as an object without blocking.
#[tokio::test]
async fn the_prefetch_reuses_only_immutable_packages() {
    let fixture = Fixture::new().await;
    let user = ObjectID::random();
    insert_live(&fixture.mock, 1, &package(user, 1)).await;
    let framework = SUI_FRAMEWORK_PACKAGE_ID;
    insert_live(&fixture.mock, 1, &package(framework, 1)).await;
    fixture
        .read(move |snapshot| {
            for id in [user, framework] {
                snapshot
                    .get_package_object(&id)
                    .expect("read the package")
                    .expect("the package exists");
            }
        })
        .await
        .unwrap();
    fixture.tables_read().await;

    let store = fixture.store();
    let reads = store.counts();

    let mut found: Vec<_> = store
        .prefetch([user, framework], later())
        .await
        .iter()
        .map(|object| object.id())
        .collect();

    found.sort();
    let mut expected = vec![user, framework];
    expected.sort();
    assert_eq!(found, expected);
    fixture.assert_latest_scans(CHECKPOINT, 1).await;
    let read = store
        .run_blocking(move |snapshot| {
            [user, framework].map(|id| snapshot.get_object(&id).map(|object| object.id()))
        })
        .await
        .unwrap();
    assert_eq!(read, [Some(user), Some(framework)]);
    assert_eq!(reads.blocking(), 0);
    assert!(fixture.tables_read().await.is_empty());
}

/// The prefetch takes a user package from the process-wide cache only at or above the checkpoint
/// where the cache found it, as a blocking read does.
#[tokio::test]
async fn the_prefetch_takes_no_package_from_the_cache_below_where_it_was_found() {
    let fixture = Fixture::new().await;
    let user = ObjectID::random();
    insert_live(&fixture.mock, 8, &package(user, 1)).await;
    fixture
        .read(move |snapshot| {
            snapshot
                .get_package_object(&user)
                .map(|found| found.is_some())
        })
        .await
        .unwrap()
        .expect("read the package at the checkpoint");
    fixture.tables_read().await;
    let before = fixture.store_at(5);
    let reads = before.counts();

    assert!(before.prefetch([user], later()).await.is_empty());

    fixture.assert_latest_scans(5, 1).await;
    let read = before
        .run_blocking(move |snapshot| snapshot.get_object(&user).is_none())
        .await
        .unwrap();
    assert!(read, "the package does not exist at checkpoint 5");
    assert_eq!(reads.blocking(), 0);
}

/// A malformed row fails only its own prefetch, regardless of key order. The blocking read
/// retries that row and reports the same error as a request without prefetch.
#[tokio::test]
async fn a_prefetched_row_that_does_not_decode_records_nothing() {
    let fixture = Fixture::new().await;

    for good_first in [true, false] {
        let mut ids = [ObjectID::random(), ObjectID::random()];
        ids.sort();
        let [good, broken] = if good_first { ids } else { [ids[1], ids[0]] };
        insert_history(&fixture.mock, good, &[(1, 1, ObjectStatus::Live)]).await;
        insert_undecodable_row(&fixture.mock, broken, 1).await;
        let store = fixture.store();
        let reads = store.counts();

        let found: Vec<_> = store
            .prefetch([good, broken], later())
            .await
            .iter()
            .map(|object| object.id())
            .collect();

        assert_eq!(found, [good], "good first: {good_first}");
        assert_eq!(
            (reads.prefetch(), reads.prefetch_failures()),
            (2, 1),
            "good first: {good_first}"
        );
        let counts = reads.clone();
        let ((good_found, blocked_on_good, broken_absent), error) =
            run_poisoned(store, move |snapshot| {
                let good_found = snapshot.get_object(&good).is_some();
                let blocked_on_good = counts.blocking();
                (
                    good_found,
                    blocked_on_good,
                    snapshot.get_object(&broken).is_none(),
                )
            })
            .await;
        assert!(good_found && broken_absent, "good first: {good_first}");
        assert_eq!(
            (blocked_on_good, reads.blocking()),
            (0, 1),
            "good first: {good_first}"
        );

        let (absent_without, error_without) = run_poisoned(fixture.store(), move |snapshot| {
            snapshot.get_object(&broken).is_none()
        })
        .await;
        assert!(absent_without, "good first: {good_first}");
        assert_eq!(error.code(), tonic::Code::Internal, "{error}");
        assert_eq!(
            (error.code(), error.to_string()),
            (error_without.code(), error_without.to_string())
        );
    }
}

/// The prefetch starts no read past the request's deadline or its own end, whichever comes
/// first, and ends a read in flight at either.
#[tokio::test]
async fn the_prefetch_reads_nothing_past_the_deadline() {
    let fixture = Fixture::new().await;
    let id = ObjectID::random();
    insert_history(&fixture.mock, id, &[(1, 1, ObjectStatus::Live)]).await;
    let limits = |deadline| ReadLimits {
        read_timeout: Duration::from_secs(10),
        deadline,
    };

    for (case, deadline, until) in [
        ("past the deadline", Instant::now(), later()),
        ("past its end", later(), Instant::now()),
    ] {
        let store = fixture.store_with(CHECKPOINT, limits(deadline));
        assert!(store.prefetch([id], until).await.is_empty(), "{case}");
        assert!(fixture.tables_read().await.is_empty(), "{case}");
        assert_eq!(store.counts().prefetch(), 0, "{case}");
    }

    fixture
        .mock
        .set_read_rows_latency(Duration::from_secs(30))
        .await;
    for (case, at_the_deadline) in [("at the deadline", true), ("at its end", false)] {
        let soon = Instant::now() + Duration::from_millis(200);
        let (deadline, until) = if at_the_deadline {
            (soon, later())
        } else {
            (later(), soon)
        };
        let store = fixture.store_with(CHECKPOINT, limits(deadline));
        let started = Instant::now();
        assert!(store.prefetch([id], until).await.is_empty(), "{case}");
        // The read timeout would end the read after ten seconds.
        assert!(started.elapsed() < Duration::from_secs(5), "{case}");
        let counts = store.counts();
        assert_eq!(
            (counts.prefetch(), counts.prefetch_failures()),
            (1, 1),
            "{case}"
        );
    }
}

/// An unchanged latest row can be reused at a higher checkpoint only with a covering interval.
#[tokio::test]
async fn unchanged_contents_cross_heights_only_with_a_covering_interval() {
    for prefetch in [false, true] {
        for intervals in [false, true] {
            let mut fixture = Fixture::with_read_cache().await;
            let cache = intervals.then(|| fixture.enable_version_cache());
            let unchanged = object(ObjectID::random(), 1, Owner::AddressOwner(SuiAddress::ZERO));
            insert_live(&fixture.mock, 1, &unchanged).await;
            let id = unchanged.id();

            let (found, _) = snapshot_answer(fixture.store(), id, prefetch).await;
            assert_eq!(found.as_ref(), Some(&unchanged));
            fixture.assert_latest_scans(CHECKPOINT, 1).await;

            if let Some(cache) = cache {
                cache.advance(CHECKPOINT, CHECKPOINT + 1, &[]).unwrap();
            }
            let (found, _) = snapshot_answer(fixture.store_at(CHECKPOINT + 1), id, !prefetch).await;
            assert_eq!(found.as_ref(), Some(&unchanged));
            fixture
                .assert_latest_scans(CHECKPOINT + 1, usize::from(!intervals))
                .await;
        }
    }
}

/// Neither the latest scan nor an exact historical read may expose a future row, even if a
/// request at a later checkpoint warmed the read cache first.
#[tokio::test]
async fn a_row_written_after_the_checkpoint_is_absent() {
    for (read_cache, read_later_first) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let case = format!("read cache: {read_cache}, read later first: {read_later_first}");
        let fixture = if read_cache {
            Fixture::with_read_cache().await
        } else {
            Fixture::new().await
        };
        let owner = Owner::AddressOwner(SuiAddress::ZERO);
        let visible = object(ObjectID::random(), 2, owner.clone());
        insert_live(&fixture.mock, CHECKPOINT, &visible).await;
        // Give the lower version a future timestamp to exercise the exact-read guard even
        // though the latest scan already sees version 2.
        insert_live(
            &fixture.mock,
            CHECKPOINT + 1,
            &with_version(visible.clone(), 1),
        )
        .await;
        let id = ObjectID::random();
        insert_live(&fixture.mock, CHECKPOINT + 1, &object(id, 1, owner)).await;
        let visible_id = visible.id();
        if read_later_first {
            let found = fixture
                .store_at(CHECKPOINT + 1)
                .run_blocking(move |snapshot| {
                    [(id, 1), (visible_id, 1), (visible_id, 2)]
                        .map(|(id, at)| snapshot.get_object_by_key(&id, version(at)).is_some())
                })
                .await
                .unwrap();
            assert_eq!(found, [true; 3], "{case}");
        }
        fixture.tables_read().await;
        let blocking = fixture
            .read(move |snapshot| snapshot.get_object_by_key(&visible_id, version(1)))
            .await
            .expect("a row written after the checkpoint is not a failed read");
        assert_eq!(blocking, None, "{case}");
        let point_reads = fixture
            .mock
            .read_rows_calls()
            .await
            .into_iter()
            .filter(|call| call.row_ranges.is_empty())
            .count();
        assert_eq!(
            point_reads,
            usize::from(!(read_cache && read_later_first)),
            "{case}"
        );

        let store = fixture.store();
        let counts = store.counts();
        let prefetched = store.prefetch([id, visible_id], later()).await;
        assert_eq!(prefetched, [visible], "{case}");
        assert_eq!(counts.prefetch_failures(), 0, "{case}");
        let absent = store
            .run_blocking(move |snapshot| {
                snapshot.get_object(&id).is_none()
                    && snapshot.get_object_by_key(&id, version(1)).is_none()
            })
            .await
            .unwrap();
        assert!(absent, "{case}");
        assert_eq!(counts.blocking(), 0, "{case}");
    }
}

/// A prefetch read does not start at or after its end, and ends at its end or after its read
/// timeout, whichever comes first.
#[tokio::test]
async fn a_prefetch_read_starts_only_before_its_end() {
    let polled = Arc::new(AtomicBool::new(false));
    let read = {
        let polled = polled.clone();
        async move {
            polled.store(true, Ordering::Relaxed);
            Ok::<_, RpcError>(())
        }
    };

    let error = read_until(read, Duration::from_secs(10), Instant::now())
        .await
        .expect_err("the read ends before it starts");

    assert!(!polled.load(Ordering::Relaxed), "{error}");
    let never = || std::future::pending::<Result<(), RpcError>>();
    let (short, long) = (Duration::from_millis(100), Duration::from_secs(60));
    let started = Instant::now();
    for (read_timeout, until) in [(short, started + long), (long, started + short)] {
        read_until(never(), read_timeout, until)
            .await
            .expect_err("the read does not end by itself");
    }
    assert!(started.elapsed() < Duration::from_secs(30));
}
