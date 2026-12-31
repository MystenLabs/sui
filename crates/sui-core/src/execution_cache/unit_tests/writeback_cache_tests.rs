// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use prometheus::default_registry;
#[cfg(not(tidehunter))]
use rand::Rng;
use rand::{SeedableRng, rngs::StdRng};
#[cfg(not(tidehunter))]
use std::time::{Duration, Instant};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};
use sui_framework::BuiltInFramework;
use sui_macros::sim_test;
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::{
    base_types::{FullObjectRef, SuiAddress, random_object_ref},
    crypto::{AccountKeyPair, deterministic_random_account_key, get_key_pair_from_rng},
    object::{MoveObject, OBJECT_START_VERSION, Owner},
    storage::RuntimeObjectResolver,
};
use sui_types::{
    effects::{TestEffectsBuilder, TransactionEffectsAPI},
    event::Event,
};
use tokio::sync::RwLock;

use super::*;
use crate::{
    authority::{AuthorityStore, test_authority_builder::TestAuthorityBuilder},
    execution_cache::ExecutionCacheAPI,
};

trait AssertInserted {
    fn assert_inserted(&self);
}

impl<T> AssertInserted for Option<T> {
    fn assert_inserted(&self) {
        assert!(self.is_none());
    }
}

impl AssertInserted for bool {
    fn assert_inserted(&self) {
        assert!(*self);
    }
}

type ActionCb = Box<dyn Fn(&mut Scenario) + Send>;

pub(crate) struct Scenario {
    pub store: Arc<AuthorityStore>,
    pub cache: Arc<WritebackCache>,

    id_map: BTreeMap<u32, ObjectID>,
    objects: BTreeMap<ObjectID, Object>,
    outputs: TransactionOutputs,
    transactions: BTreeSet<TransactionDigest>,

    action_count: Arc<AtomicU32>,
    do_after: Option<(u32, ActionCb)>,
}

impl Scenario {
    async fn new(do_after: Option<(u32, ActionCb)>, action_count: Arc<AtomicU32>) -> Self {
        let authority = TestAuthorityBuilder::new().build().await;
        let store = authority.database_for_testing().clone();

        static METRICS: once_cell::sync::Lazy<Arc<ExecutionCacheMetrics>> =
            once_cell::sync::Lazy::new(|| Arc::new(ExecutionCacheMetrics::new(default_registry())));

        let cache = Arc::new(WritebackCache::new(
            &Default::default(),
            store.clone(),
            (*METRICS).clone(),
            BackpressureManager::new_for_tests(),
        ));
        Self {
            store,
            cache,
            id_map: BTreeMap::new(),
            objects: BTreeMap::new(),
            outputs: Self::new_outputs(),
            transactions: BTreeSet::new(),

            action_count,
            do_after,
        }
    }

    fn cache(&self) -> &dyn ExecutionCacheAPI {
        &*self.cache
    }

    fn count_action(&mut self) {
        let prev = self.action_count.fetch_add(1, Ordering::Relaxed);
        if let Some((count, _)) = &self.do_after
            && prev == *count
        {
            let (_, f) = self.do_after.take().unwrap();
            f(self);
        }
    }

    // This method runs a test scenario multiple times, and each time it clears the
    // evictable caches after a different step.
    pub async fn iterate<F, Fut>(f: F)
    where
        F: Fn(Scenario) -> Fut,
        Fut: Future<Output = ()>,
    {
        // run once to get a baseline
        println!("running baseline");
        let num_steps = {
            let count = Arc::new(AtomicU32::new(0));
            let fut = f(Scenario::new(None, count.clone()).await);
            fut.await;
            count.load(Ordering::Relaxed)
        };

        for i in 0..num_steps {
            println!("running with cache eviction after step {}", i);
            let count = Arc::new(AtomicU32::new(0));
            let action = Box::new(|s: &mut Scenario| {
                println!("evict_caches()");
                s.evict_caches();
            });
            let fut = f(Scenario::new(Some((i, action)), count.clone()).await);
            fut.await;
        }
    }

    fn new_outputs() -> TransactionOutputs {
        let mut rng = StdRng::from_seed([0; 32]);
        let (sender, keypair): (SuiAddress, AccountKeyPair) = get_key_pair_from_rng(&mut rng);
        let (receiver, _): (SuiAddress, AccountKeyPair) = get_key_pair_from_rng(&mut rng);

        // Tx is opaque to the cache, so we just build a dummy tx. The only requirement is
        // that it has a unique digest every time.
        let tx = TestTransactionBuilder::new(sender, random_object_ref(), 100)
            .transfer(
                FullObjectRef::from_fastpath_ref(random_object_ref()),
                receiver,
            )
            .build_and_sign(&keypair);

        let tx = VerifiedTransaction::new_unchecked(tx);
        let events: TransactionEvents = Default::default();

        let effects = TestEffectsBuilder::new(tx.inner()).build();

        TransactionOutputs {
            transaction: Arc::new(tx),
            effects,
            events,
            unchanged_loaded_runtime_objects: Default::default(),
            accumulator_events: Default::default(),
            markers: Default::default(),
            wrapped: Default::default(),
            deleted: Default::default(),
            written: Default::default(),
        }
    }

    fn new_object() -> Object {
        let id = ObjectID::random();
        let (owner, _) = deterministic_random_account_key();
        Object::new_move(
            MoveObject::new_gas_coin(OBJECT_START_VERSION, id, 100),
            Owner::AddressOwner(owner),
            TransactionDigest::ZERO,
        )
    }

    fn new_package() -> Object {
        use sui_move_build::BuildConfig;

        // add object_basics package object to genesis, since lots of test use it
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push("src/unit_tests/data/object_basics");
        let modules: Vec<_> = BuildConfig::new_for_testing()
            .build(&path)
            .unwrap()
            .get_modules()
            .cloned()
            .collect();
        let digest = TransactionDigest::genesis_marker();
        Object::new_package_for_testing(&modules, digest, BuiltInFramework::genesis_move_packages())
            .unwrap()
    }

    fn new_child(owner: ObjectID) -> Object {
        let id = ObjectID::random();
        Object::new_move(
            MoveObject::new_gas_coin(OBJECT_START_VERSION, id, 100),
            Owner::ObjectOwner(owner.into()),
            TransactionDigest::ZERO,
        )
    }

    fn inc_version_by(object: Object, delta: u64) -> Object {
        let version = object.version();
        let mut inner = object.into_inner();
        inner
            .data
            .try_as_move_mut()
            .unwrap()
            .increment_version_to(SequenceNumber::from_u64(version.value() + delta));
        inner.into()
    }

    pub fn with_child(&mut self, short_id: u32, owner: u32) {
        let owner_id = self.id_map.get(&owner).expect("no such object");
        let object = Self::new_child(*owner_id);
        let id = object.id();
        assert!(self.id_map.insert(short_id, id).is_none());
        self.outputs.written.insert(id, object.clone());
        self.objects.insert(id, object).assert_inserted();
    }

    pub fn with_created(&mut self, short_ids: &[u32]) {
        // for every id in short_ids, create an object with that id if it doesn't exist
        for short_id in short_ids {
            let object = Self::new_object();
            let id = object.id();
            assert!(self.id_map.insert(*short_id, id).is_none());
            self.outputs.written.insert(id, object.clone());
            self.objects.insert(id, object).assert_inserted();
        }
    }

    pub fn with_events(&mut self) {
        let mut events: TransactionEvents = Default::default();
        events.data.push(Event::random_for_testing());

        let effects = TestEffectsBuilder::new(self.outputs.transaction.inner())
            .with_events_digest(events.digest())
            .build();
        self.outputs.events = events;
        self.outputs.effects = effects;
    }

    pub fn with_packages(&mut self, short_ids: &[u32]) {
        for short_id in short_ids {
            let object = Self::new_package();
            let id = object.id();
            assert!(self.id_map.insert(*short_id, id).is_none());
            self.outputs.written.insert(id, object.clone());
            self.objects.insert(id, object).assert_inserted();
        }
    }

    pub fn with_mutated(&mut self, short_ids: &[u32]) {
        self.with_mutated_version_delta(short_ids, 1);
    }

    pub fn with_mutated_version_delta(&mut self, short_ids: &[u32], delta: u64) {
        // for every id in short_ids, assert than an object with that id exists, and
        // mutate it
        for short_id in short_ids {
            let id = self.id_map.get(short_id).expect("object not found");
            let object = self.objects.get(id).cloned().expect("object not found");
            let object = Self::inc_version_by(object, delta);
            self.objects.insert(*id, object.clone());
            self.outputs.written.insert(object.id(), object);
        }
    }

    pub fn with_deleted(&mut self, short_ids: &[u32]) {
        // for every id in short_ids, assert than an object with that id exists, and
        // delete it
        for short_id in short_ids {
            let id = self.id_map.get(short_id).expect("object not found");
            let object = self.objects.remove(id).expect("object not found");
            let mut object_ref = object.compute_object_reference();
            // in the authority this would be set to the lamport version of the tx
            object_ref.1.increment();
            self.outputs.deleted.push(object_ref.into());
        }
    }

    pub fn with_wrapped(&mut self, short_ids: &[u32]) {
        // for every id in short_ids, assert than an object with that id exists, and
        // wrap it
        for short_id in short_ids {
            let id = self.id_map.get(short_id).expect("object not found");
            let object = self.objects.get(id).cloned().expect("object not found");
            let mut object_ref = object.compute_object_reference();
            // in the authority this would be set to the lamport version of the tx
            object_ref.1.increment();
            self.outputs.wrapped.push(object_ref.into());
        }
    }

    pub fn with_received(&mut self, short_ids: &[u32]) {
        // for every id in short_ids, assert than an object with that id exists, that
        // it was written at its current version (which proves it was mutated) and then
        // write a received marker for it
        for short_id in short_ids {
            let id = self.id_map.get(short_id).expect("object not found");
            let object = self.objects.get(id).cloned().expect("object not found");
            self.outputs
                .written
                .get(id)
                .filter(|o| o.compute_object_reference() == object.compute_object_reference())
                .expect("received object must have been written");
            self.outputs.markers.push((
                object.compute_full_object_reference().into(),
                MarkerValue::Received,
            ));
        }
    }

    pub fn take_outputs(&mut self) -> Arc<TransactionOutputs> {
        let mut outputs = Self::new_outputs();
        std::mem::swap(&mut self.outputs, &mut outputs);
        Arc::new(outputs)
    }

    // Commit the current tx to the cache, return its digest, and reset the transaction
    // outputs to a new empty one.
    pub async fn do_tx(&mut self) -> TransactionDigest {
        // Resets outputs, but not objects, so that subsequent runs must respect
        // the state so far.
        let outputs = self.take_outputs();

        let tx = *outputs.transaction.digest();
        assert!(self.transactions.insert(tx), "transaction is not unique");

        self.cache()
            .write_transaction_outputs(1 /* epoch */, outputs.clone());

        self.count_action();
        tx
    }

    // commit a transaction to the database
    pub async fn commit(&mut self, tx: TransactionDigest) -> SuiResult {
        let batch = self.cache().build_db_batch(1, &[tx]);
        self.cache().commit_transaction_outputs(1, batch, &[tx]);
        self.count_action();
        Ok(())
    }

    pub fn clear_state_end_of_epoch(&self) {
        let execution_guard = RwLock::new(1u64);
        let lock = execution_guard.try_write().unwrap();
        self.cache().clear_state_end_of_epoch(&lock);
    }

    pub fn evict_caches(&self) {
        self.cache.clear_caches_and_assert_empty();
    }

    pub fn reset_cache(&mut self) {
        self.cache = Arc::new(WritebackCache::new(
            &Default::default(),
            self.store.clone(),
            self.cache.metrics.clone(),
            BackpressureManager::new_for_tests(),
        ));

        // reset the scenario state to match the db
        let reverse_id_map: BTreeMap<_, _> = self.id_map.iter().map(|(k, v)| (*v, *k)).collect();
        self.objects.clear();

        self.store.iter_live_object_set(false).for_each(|o| {
            let LiveObject::Normal(o) = o else {
                panic!("expected normal object")
            };
            let id = o.id();
            // genesis objects are not managed by Scenario, ignore them
            if reverse_id_map.contains_key(&id) {
                self.objects.insert(id, o);
            }
        });
    }

    pub fn assert_live(&self, short_ids: &[u32]) {
        for short_id in short_ids {
            let id = self.id_map.get(short_id).expect("no such object");
            let expected = self.objects.get(id).expect("no such object");
            let version = expected.version();
            assert_eq!(
                self.cache().get_object_by_key(id, version).unwrap(),
                *expected
            );
            assert_eq!(self.cache().get_object(&expected.id()).unwrap(), *expected);
            // TODO: enable after lock caching is implemented
            // assert!(!self
            //  .cache()
            //  .get_lock(expected.compute_object_reference(), 1)
            //  .unwrap()
            //  .is_locked());
        }
    }

    pub fn assert_packages(&self, short_ids: &[u32]) {
        self.assert_live(short_ids);
        for short_id in short_ids {
            let id = self.id_map.get(short_id).expect("no such object");
            self.cache()
                .get_package_object(id)
                .expect("no such package");
        }
    }

    pub fn get_from_dirty_cache(&self, short_id: u32) -> Option<Object> {
        let id = self.id_map.get(&short_id).expect("no such object");
        let object = self.objects.get(id).expect("no such object");
        self.cache
            .dirty
            .objects
            .get(id)?
            .get(&object.version())
            .map(|e| e.unwrap_object().clone())
    }

    pub fn assert_dirty(&self, short_ids: &[u32]) {
        // assert that all ids are in the dirty cache
        for short_id in short_ids {
            let id = self.id_map.get(short_id).expect("no such object");
            let object = self.objects.get(id).expect("no such object");
            assert_eq!(
                *object,
                self.get_from_dirty_cache(*short_id)
                    .expect("no such object in dirty cache")
            );
        }
    }

    pub fn assert_not_dirty(&self, short_ids: &[u32]) {
        for short_id in short_ids {
            assert!(
                self.get_from_dirty_cache(*short_id).is_none(),
                "object exists in dirty cache"
            );
        }
    }

    pub fn assert_cached(&self, short_ids: &[u32]) {
        for short_id in short_ids {
            let id = self.id_map.get(short_id).expect("no such object");
            let object = self.objects.get(id).expect("no such object");
            assert_eq!(
                self.cache
                    .cached
                    .object_cache
                    .get(id)
                    .unwrap()
                    .lock()
                    .get(&object.version())
                    .unwrap()
                    .unwrap_object()
                    .clone(),
                *object
            );
        }
    }

    pub fn assert_received(&self, short_ids: &[u32]) {
        for short_id in short_ids {
            let id = self.id_map.get(short_id).expect("no such object");
            let object = self.objects.get(id).expect("no such object");
            assert_eq!(
                self.cache()
                    .get_object_by_key(id, object.version())
                    .unwrap(),
                *object
            );
            assert!(self.cache().have_received_object_at_version(
                FullObjectKey::new(object.full_id(), object.version()),
                1,
            ));
        }
    }

    pub fn assert_not_exists(&self, short_ids: &[u32]) {
        for short_id in short_ids {
            let id = self.id_map.get(short_id).expect("no such id");

            assert!(
                self.cache().get_object(id).is_none(),
                "object exists in cache"
            );
        }
    }

    pub fn obj_id(&self, short_id: u32) -> ObjectID {
        *self.id_map.get(&short_id).expect("no such id")
    }

    pub fn object(&self, short_id: u32) -> Object {
        self.objects
            .get(&self.obj_id(short_id))
            .expect("no such object")
            .clone()
    }
}

#[tokio::test]
async fn test_uncommitted() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        s.with_created(&[1, 2]);
        s.do_tx().await;

        s.assert_live(&[1, 2]);
        s.reset_cache();
        s.assert_not_exists(&[1, 2]);
    })
    .await;
}

#[tokio::test]
async fn test_committed() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        s.with_created(&[1, 2]);
        let tx = s.do_tx().await;

        s.assert_live(&[1, 2]);
        s.assert_dirty(&[1, 2]);
        let batch = s.cache().build_db_batch(1, &[tx]);
        s.cache().commit_transaction_outputs(1, batch, &[tx]);
        s.assert_not_dirty(&[1, 2]);
        s.assert_cached(&[1, 2]);

        s.reset_cache();
        s.assert_live(&[1, 2]);
    })
    .await;
}

#[tokio::test]
async fn test_mutated() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        s.with_created(&[1, 2]);
        s.do_tx().await;

        s.with_mutated(&[1, 2]);
        s.do_tx().await;

        s.assert_live(&[1, 2]);
    })
    .await;
}

#[tokio::test]
async fn test_deleted() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        s.with_created(&[1, 2]);
        s.do_tx().await;

        s.with_deleted(&[1]);
        s.do_tx().await;

        s.assert_live(&[2]);
        s.assert_not_exists(&[1]);
    })
    .await;
}

#[tokio::test]
async fn test_wrapped() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        s.with_created(&[1, 2]);
        s.do_tx().await;

        s.with_wrapped(&[1]);
        s.do_tx().await;

        s.assert_live(&[2]);
        s.assert_not_exists(&[1]);
    })
    .await;
}

#[tokio::test]
async fn test_received() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        s.with_created(&[1, 2]);
        s.do_tx().await;

        s.with_mutated(&[1, 2]);
        s.with_received(&[1]);
        s.do_tx().await;

        s.assert_received(&[1]);
        s.assert_live(&[1, 2]);
    })
    .await;
}

#[tokio::test]
async fn test_extra_outputs() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        // make sure that events, effects, transactions are all
        // returned correctly no matter the cache state.
        s.with_created(&[1, 2]);
        s.with_events();

        let tx = s.do_tx().await;

        s.cache.get_transaction_block(&tx).unwrap();
        let fx = s.cache.get_executed_effects(&tx).unwrap();
        let _events_digest = fx.events_digest().unwrap();
        s.cache.get_events(&tx).unwrap();

        s.commit(tx).await.unwrap();

        s.cache.get_transaction_block(&tx).unwrap();
        s.cache.get_executed_effects(&tx).unwrap();
        s.cache.get_events(&tx).unwrap();

        // clear cache
        s.reset_cache();

        s.cache.get_transaction_block(&tx).unwrap();
        s.cache.get_executed_effects(&tx).unwrap();
        s.cache.get_events(&tx).unwrap();

        s.with_created(&[3]);
        let tx = s.do_tx().await;

        // when Events is empty, it should be treated as None
        let fx = s.cache.get_executed_effects(&tx).unwrap();
        assert!(fx.events_digest().is_none());
        assert!(
            s.cache.get_events(&tx).is_none(),
            "empty events should be none"
        );

        s.commit(tx).await.unwrap();
        assert!(
            s.cache.get_events(&tx).is_none(),
            "empty events should be none"
        );

        s.reset_cache();
        assert!(
            s.cache.get_events(&tx).is_none(),
            "empty events should be none"
        );
    })
    .await;
}

#[tokio::test]
#[should_panic(expected = "version must be the oldest in the map")]
async fn test_out_of_order_commit() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        s.with_created(&[1, 2]);
        s.do_tx().await;

        s.with_mutated(&[1, 2]);
        let tx2 = s.do_tx().await;

        s.commit(tx2).await.unwrap_err();
    })
    .await;
}

#[tokio::test]
async fn test_lt_or_eq() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        let check_all_versions = |s: &Scenario| {
            for i in 1u64..=3 {
                let v = SequenceNumber::from_u64(i);
                assert_eq!(
                    s.cache()
                        .find_object_lt_or_eq_version(s.obj_id(1), v)
                        .unwrap()
                        .version(),
                    v
                );
            }
        };

        // make 3 versions of the object
        s.with_created(&[1]);
        let tx1 = s.do_tx().await;
        s.with_mutated(&[1]);
        let tx2 = s.do_tx().await;
        s.with_mutated(&[1]);
        let tx3 = s.do_tx().await;

        // make sure we find the correct version regardless of which
        // txns are committed vs uncommitted. Scenario::iterate repeats
        // the test with cache eviction at each possible point.
        check_all_versions(&s);
        s.commit(tx1).await.unwrap();
        check_all_versions(&s);
        s.commit(tx2).await.unwrap();
        check_all_versions(&s);
        s.commit(tx3).await.unwrap();
        check_all_versions(&s);
    })
    .await;
}

#[tokio::test]
async fn test_lt_or_eq_caching() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        // make 3 versions of the object
        s.with_created(&[1]);
        let tx1 = s.do_tx().await;
        s.with_mutated_version_delta(&[1], 2);
        let tx2 = s.do_tx().await;
        s.with_mutated_version_delta(&[1], 2);
        let tx3 = s.do_tx().await;
        s.commit(tx1).await.unwrap();
        s.commit(tx2).await.unwrap();
        s.commit(tx3).await.unwrap();

        s.reset_cache();

        let check_version = |lookup_version: u64, expected_version: u64| {
            let lookup_version = SequenceNumber::from_u64(lookup_version);
            let expected_version = SequenceNumber::from_u64(expected_version);
            assert_eq!(
                s.cache()
                    .find_object_lt_or_eq_version(s.obj_id(1), lookup_version)
                    .unwrap()
                    .version(),
                expected_version
            );
        };

        // latest object not yet cached
        assert!(!s.cache.object_by_id_cache.contains_key(&s.obj_id(1)));

        // version <= 0 does not exist
        assert!(
            s.cache()
                .find_object_lt_or_eq_version(s.obj_id(1), 0.into())
                .is_none()
        );

        // query above populates cache
        assert_eq!(
            s.cache
                .object_by_id_cache
                .get(&s.obj_id(1))
                .unwrap()
                .lock()
                .version()
                .unwrap()
                .value(),
            5
        );

        // all queries get correct answer with a populated cache
        check_version(1, 1);
        check_version(2, 1);
        check_version(3, 3);
        check_version(4, 3);
        check_version(5, 5);
        check_version(6, 5);
        check_version(7, 5);
    })
    .await;
}

#[tokio::test]
async fn test_lt_or_eq_with_cached_tombstone() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        // make an object, and a tombstone
        s.with_created(&[1]);
        let tx1 = s.do_tx().await;
        s.with_deleted(&[1]);
        let tx2 = s.do_tx().await;
        s.commit(tx1).await.unwrap();
        s.commit(tx2).await.unwrap();

        s.reset_cache();

        let check_version = |lookup_version: u64, expected_version: Option<u64>| {
            let lookup_version = SequenceNumber::from_u64(lookup_version);
            assert_eq!(
                s.cache()
                    .find_object_lt_or_eq_version(s.obj_id(1), lookup_version)
                    .map(|v| v.version()),
                expected_version.map(SequenceNumber::from_u64)
            );
        };

        // latest object not yet cached
        assert!(!s.cache.object_by_id_cache.contains_key(&s.obj_id(1)));

        // version 2 is deleted
        check_version(2, None);

        // checking the version pulled the tombstone into the cache
        assert!(s.cache.object_by_id_cache.contains_key(&s.obj_id(1)));

        // version 1 is still found, tombstone in cache is ignored
        check_version(1, Some(1));
    })
    .await;
}

/// `find_object_or_tombstone_lt_or_eq_version_unlocked` returns the newest entry at or below the
/// bound, live or a tombstone, and whether it was committed, whether the versions are
/// uncommitted, committed, or only in the store, whichever way the store read treats range
/// deletions, and fills no cache. With a wrap at 5 committed, and the object unwrapped at 7,
/// wrapped at 9 and unwrapped at 11 not yet committed, a bound of 10 finds the wrap at 9, not the
/// committed one at 5. An object whose latest entry is its deletion returns that tombstone for
/// every bound at or above it. For live entries it agrees with `find_object_lt_or_eq_version`.
#[tokio::test]
async fn test_object_or_tombstone_lt_or_eq_unlocked() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        // Created at 1, mutated to 4, wrapped at 5, unwrapped at 7, mutated to 8, wrapped at 9,
        // and unwrapped at 11.
        s.with_created(&[1]);
        let created = s.do_tx().await;
        s.with_mutated_version_delta(&[1], 3);
        let mutated = s.do_tx().await;
        s.with_wrapped(&[1]);
        let wrapped = s.do_tx().await;
        s.with_mutated_version_delta(&[1], 3);
        let unwrapped = s.do_tx().await;
        s.with_mutated(&[1]);
        let mutated_again = s.do_tx().await;
        s.with_wrapped(&[1]);
        let wrapped_again = s.do_tx().await;
        s.with_mutated_version_delta(&[1], 3);
        let unwrapped_again = s.do_tx().await;
        // A second object, created at 1 and deleted at 2.
        s.with_created(&[2]);
        let created_second = s.do_tx().await;
        let deleted_id = s.obj_id(2);
        s.with_deleted(&[2]);
        let deleted = s.do_tx().await;

        // Each bound's newest entry: its version, and whether it is live.
        let expected = |bound: u64| match bound {
            0 => None,
            1..=3 => Some((1, true)),
            4 => Some((4, true)),
            5 | 6 => Some((5, false)),
            7 => Some((7, true)),
            8 => Some((8, true)),
            9 | 10 => Some((9, false)),
            _ => Some((11, true)),
        };
        // `committed_through`: the highest version of the first object committed so far. The
        // second object's versions are committed with the first one's last.
        let check = |s: &Scenario, committed_through: u64| {
            let id = s.obj_id(1);
            let find = |object_id, version| {
                let found = s
                    .cache()
                    .find_object_or_tombstone_lt_or_eq_version_unlocked(object_id, version);
                if let Some(found) = &found {
                    let found_version = match &found.entry {
                        ObjectOrTombstone::Object(object) => object.version(),
                        ObjectOrTombstone::Tombstone((_, version, _)) => *version,
                    };
                    let committed = if object_id == id {
                        found_version.value() <= committed_through
                    } else {
                        committed_through == u64::MAX
                    };
                    assert_eq!(found.committed, committed, "{found:?}");
                }
                found.map(|found| found.entry)
            };
            for bound in 0..=12 {
                let version = SequenceNumber::from_u64(bound);
                let entry = match find(id, version) {
                    Some(ObjectOrTombstone::Object(object)) => {
                        Some((object.version().value(), true))
                    }
                    Some(ObjectOrTombstone::Tombstone((tombstone_id, removed_at, digest))) => {
                        assert_eq!(tombstone_id, id);
                        assert!(digest.is_wrapped(), "{digest:?}");
                        Some((removed_at.value(), false))
                    }
                    None => None,
                };
                assert_eq!(entry, expected(bound), "bound {bound}");
                // Execution's lookup reads the same entry, and a tombstone as no object.
                assert_eq!(
                    s.cache()
                        .find_object_lt_or_eq_version(id, version)
                        .map(|object| object.version().value()),
                    entry.filter(|&(_, live)| live).map(|(version, _)| version),
                    "bound {bound}"
                );
            }

            for bound in 0..=4 {
                let version = SequenceNumber::from_u64(bound);
                let entry = find(deleted_id, version);
                match bound {
                    0 => assert!(entry.is_none(), "{entry:?}"),
                    1 => assert!(
                        matches!(&entry, Some(ObjectOrTombstone::Object(object))
                            if object.version().value() == 1),
                        "{entry:?}"
                    ),
                    _ => assert!(
                        matches!(
                            entry,
                            Some(ObjectOrTombstone::Tombstone(tombstone))
                                if tombstone == (
                                    deleted_id,
                                    SequenceNumber::from_u64(2),
                                    ObjectDigest::OBJECT_DIGEST_DELETED,
                                )
                        ),
                        "bound {bound}: {entry:?}"
                    ),
                }
            }
        };

        check(&s, 0);
        for tx in [created, mutated, wrapped] {
            s.commit(tx).await.unwrap();
        }
        check(&s, 5);
        for tx in [
            unwrapped,
            mutated_again,
            wrapped_again,
            unwrapped_again,
            created_second,
            deleted,
        ] {
            s.commit(tx).await.unwrap();
        }
        check(&s, u64::MAX);

        // From the store alone, whose newest row at or below the bound can be a tombstone. The
        // lookup fills no cache.
        s.reset_cache();
        for id in [s.obj_id(1), deleted_id] {
            for bound in 0..=12 {
                s.cache()
                    .find_object_or_tombstone_lt_or_eq_version_unlocked(id, bound.into());
            }
            assert!(!s.cache.object_by_id_cache.contains_key(&id));
            assert!(s.cache.cached.object_cache.get(&id).is_none());
        }
        check(&s, u64::MAX);
    })
    .await;
}

#[sim_test]
async fn test_write_transaction_outputs_is_sync() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        s.with_created(&[1, 2]);
        let outputs = s.take_outputs();
        // assert that write_transaction_outputs is sync in non-simtest, which causes the
        // fail_point_async! macros above to be elided
        s.cache.write_transaction_outputs(1, outputs);
    })
    .await;
}

#[tokio::test]
async fn test_revert_unnecessary() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        s.with_created(&[1]);
        s.do_tx().await;
        s.clear_state_end_of_epoch();
    })
    .await;
}

#[tokio::test]
async fn test_clear_state_update_created() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        // newly created object
        s.with_created(&[1]);
        s.do_tx().await;
        s.assert_live(&[1]);

        s.clear_state_end_of_epoch();

        s.assert_not_exists(&[1]);
    })
    .await;
}

#[tokio::test]
async fn test_clear_state_update_mutated() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        let v1 = {
            s.with_created(&[1]);
            let tx = s.do_tx().await;
            s.commit(tx).await.unwrap();
            s.cache().get_object(&s.obj_id(1)).unwrap().version()
        };

        s.with_mutated(&[1]);
        s.do_tx().await;

        s.clear_state_end_of_epoch();

        let version_after_clear = s.cache().get_object(&s.obj_id(1)).unwrap().version();
        assert_eq!(v1, version_after_clear);
    })
    .await;
}

#[tokio::test]
async fn test_invalidate_package_cache_on_clear() {
    telemetry_subscribers::init_for_testing();
    Scenario::iterate(|mut s| async move {
        s.with_created(&[1]);
        s.with_packages(&[2]);
        s.do_tx().await;

        s.assert_live(&[1]);
        s.assert_packages(&[2]);

        s.clear_state_end_of_epoch();

        assert!(
            s.cache()
                .get_package_object(&s.obj_id(2))
                .unwrap()
                .is_none()
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn test_concurrent_readers() {
    telemetry_subscribers::init_for_testing();

    let mut s = Scenario::new(None, Arc::new(AtomicU32::new(0))).await;
    let cache = s.cache.clone();
    let mut txns = Vec::new();

    for i in 0..100 {
        let parent_id = i * 2;
        let child_id = i * 2 + 1;
        s.with_created(&[parent_id]);
        s.with_child(child_id, parent_id);
        let child_full_id = s.obj_id(child_id);
        let tx1 = s.take_outputs();

        s.with_mutated(&[parent_id]);
        s.with_deleted(&[child_id]);
        let tx2 = s.take_outputs();

        txns.push((
            tx1,
            tx2,
            s.object(parent_id).compute_object_reference(),
            child_full_id,
        ));
    }

    let barrier = Arc::new(tokio::sync::Barrier::new(2));

    let t1 = {
        let txns = txns.clone();
        let cache = cache.clone();
        let barrier = barrier.clone();
        tokio::task::spawn(async move {
            for (tx1, tx2, _, _) in txns {
                println!("writing tx1");
                cache.write_transaction_outputs(1, tx1);

                barrier.wait().await;
                println!("writing tx2");
                cache.write_transaction_outputs(1, tx2);
            }
        })
    };

    let t2 = {
        let txns = txns.clone();
        let cache = cache.clone();
        let barrier = barrier.clone();
        tokio::task::spawn(async move {
            for (_, _, parent_ref, child_id) in txns {
                barrier.wait().await;

                println!("parent: {:?}", parent_ref);
                loop {
                    let parent = cache.get_object_by_key(&parent_ref.0, parent_ref.1);
                    if parent.is_none() {
                        tokio::task::yield_now().await;
                        continue;
                    }
                    assert_eq!(parent.unwrap().version(), parent_ref.1);
                    break;
                }
                let child = cache
                    .read_child_object(&parent_ref.0, &child_id, parent_ref.1)
                    .unwrap();
                assert!(child.is_none(), "Inconsistent child read detected");
            }
        })
    };

    t1.await.unwrap();
    t2.await.unwrap();
}

#[tokio::test]
#[cfg(not(tidehunter))] // something about metrics initialization in this test does not work w/ tidheunter build and cause 'AlreadyReg' error
async fn latest_object_cache_race_test() {
    telemetry_subscribers::init_for_testing();
    let authority = TestAuthorityBuilder::new().build().await;

    let store = authority.database_for_testing().clone();

    static METRICS: once_cell::sync::Lazy<Arc<ExecutionCacheMetrics>> =
        once_cell::sync::Lazy::new(|| Arc::new(ExecutionCacheMetrics::new(default_registry())));

    let cache = Arc::new(WritebackCache::new(
        &Default::default(),
        store.clone(),
        (*METRICS).clone(),
        BackpressureManager::new_for_tests(),
    ));

    let object_id = ObjectID::random();
    let owner = SuiAddress::random_for_testing_only();

    // a writer thread that keeps writing new versions
    let writer = {
        let cache = cache.clone();
        let start = Instant::now();
        std::thread::spawn(move || {
            let mut version = OBJECT_START_VERSION;
            while start.elapsed() < Duration::from_secs(2) {
                let object = Object::with_id_owner_version_for_testing(
                    object_id,
                    version,
                    Owner::AddressOwner(owner),
                );

                cache.write_object_entry(&object_id, version, object.into());

                version = version.next();
            }
        })
    };

    // a reader thread that pretends it saw some previous version on the db
    let reader = {
        let cache = cache.clone();
        let start = Instant::now();
        std::thread::spawn(move || {
            while start.elapsed() < Duration::from_secs(2) {
                // If you move the get_ticket_for_read to after we get the latest version,
                // the test will fail! (this is good, it means the test is doing something)
                let ticket = cache.object_by_id_cache.get_ticket_for_read(&object_id);

                // get the latest version, but then let it become stale
                let Some(latest_version) = cache
                    .dirty
                    .objects
                    .get(&object_id)
                    .and_then(|e| e.value().get_highest().map(|v| v.0))
                else {
                    continue;
                };

                // with probability 0.1, sleep for 1µs, so that we are further out of date.
                if rand::thread_rng().gen_bool(0.1) {
                    std::thread::sleep(Duration::from_micros(1));
                }

                let object = Object::with_id_owner_version_for_testing(
                    object_id,
                    latest_version,
                    Owner::AddressOwner(owner),
                );

                // because we obtained the ticket before reading the object, we will not write a stale
                // version to the cache.
                cache.cache_latest_object_by_id(
                    &object_id,
                    LatestObjectCacheEntry::Object(latest_version, object.into()),
                    ticket,
                );
            }
        })
    };

    // a thread that just invalidates the cache as fast as it can
    let invalidator = {
        let cache = cache.clone();
        let start = Instant::now();
        std::thread::spawn(move || {
            while start.elapsed() < Duration::from_secs(2) {
                cache.object_by_id_cache.invalidate(&object_id);
                // sleep for 1 to 10µs
                std::thread::sleep(Duration::from_micros(rand::thread_rng().gen_range(1..10)));
            }
        })
    };

    // a thread that does nothing but watch to see if the cache goes back in time
    let checker = {
        let cache = cache.clone();
        let start = Instant::now();
        std::thread::spawn(move || {
            let mut latest = OBJECT_START_VERSION;

            while start.elapsed() < Duration::from_secs(2) {
                let Some(cur) = cache
                    .object_by_id_cache
                    .get(&object_id)
                    .and_then(|e| e.lock().version())
                else {
                    continue;
                };

                assert!(cur >= latest, "{} >= {}", cur, latest);
                latest = cur;
            }
        })
    };

    writer.join().unwrap();
    reader.join().unwrap();
    checker.join().unwrap();
    invalidator.join().unwrap();
}

#[tokio::test]
async fn test_transaction_cache_race() {
    telemetry_subscribers::init_for_testing();

    let mut s = Scenario::new(None, Arc::new(AtomicU32::new(0))).await;
    let cache = s.cache.clone();
    let mut txns = Vec::new();

    for i in 0..1000 {
        let a = i * 4;
        s.with_created(&[a]);
        s.do_tx().await;

        let outputs = s.take_outputs();
        let tx = (*outputs.transaction).clone();
        let effects = outputs.effects.clone();

        txns.push((tx, effects));
    }

    let barrier = Arc::new(std::sync::Barrier::new(2));

    let t1 = {
        let txns = txns.clone();
        let cache = cache.clone();
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            for (i, (tx, effects)) in txns.into_iter().enumerate() {
                barrier.wait();
                // test both single and multi insert
                if i % 2 == 0 {
                    cache.insert_transaction_and_effects(&tx, &effects);
                } else {
                    cache.multi_insert_transaction_and_effects(&[VerifiedExecutionData::new(
                        tx, effects,
                    )]);
                }
            }
        })
    };

    let t2 = {
        let txns = txns.clone();
        let cache = cache.clone();
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            for (tx, _) in txns {
                barrier.wait();
                cache.get_transaction_block(tx.digest());
            }
        })
    };

    t1.join().unwrap();
    t2.join().unwrap();
}

// Regression test for the race described in Mark's original report: an account at
// version V is deleted by a settlement tx that writes a tombstone at V+1, but the
// barrier tx that bumps the root from V to V+1 has not yet run. In that window a
// reader observes (live object at V, tombstone at V+1, root at V). The consistent
// read must cap the account read at the root version instead of reading the latest
// account tombstone.
#[sim_test]
async fn test_get_consistent_latest_account_amount_race_with_pending_settlement() {
    use crate::accumulators::funds_read::AccountFundsRead;
    use sui_types::{
        SUI_ACCUMULATOR_ROOT_OBJECT_ID, accumulator_root::AccumulatorValue, balance::Balance,
        gas_coin::GAS,
    };

    let authority = TestAuthorityBuilder::new().build().await;
    let store = authority.database_for_testing().clone();

    static METRICS: once_cell::sync::Lazy<Arc<ExecutionCacheMetrics>> =
        once_cell::sync::Lazy::new(|| Arc::new(ExecutionCacheMetrics::new(default_registry())));

    let cache = Arc::new(WritebackCache::new(
        &Default::default(),
        store.clone(),
        (*METRICS).clone(),
        BackpressureManager::new_for_tests(),
    ));

    // Pre-settlement state: root and live account are both at V.
    let v = SequenceNumber::from_u64(10);
    let root_object = Object::with_id_owner_version_for_testing(
        SUI_ACCUMULATOR_ROOT_OBJECT_ID,
        v,
        Owner::Shared {
            initial_shared_version: SequenceNumber::from_u64(1),
        },
    );
    cache.write_object_entry(&SUI_ACCUMULATOR_ROOT_OBJECT_ID, v, root_object.into());

    let (owner, _) = deterministic_random_account_key();
    let balance_type_tag: sui_types::TypeTag = Balance::type_(GAS::type_tag()).into();
    let expected_balance: u64 = 1_000;
    let account =
        AccumulatorValue::create_for_testing(owner, balance_type_tag.clone(), expected_balance);
    let account_id = AccumulatorValue::get_field_id(owner, &balance_type_tag).unwrap();
    assert_eq!(account.id(), *account_id.inner());
    let mut account_inner = account.into_inner();
    account_inner
        .data
        .try_as_move_mut()
        .unwrap()
        .increment_version_to(v);
    let account: Object = account_inner.into();
    cache.write_object_entry(account_id.inner(), v, account.into());

    // Simulate partial settlement: the settlement tx has written a tombstone for the
    // account at V+1 (deleting it), but the barrier has NOT yet bumped the root from
    // V to V+1.
    cache.write_object_entry(account_id.inner(), v.next(), ObjectEntry::Deleted);

    assert_eq!(
        AccountFundsRead::get_latest_account_amount(&*cache, &account_id),
        0
    );

    // The consistent read must observe the pre-settlement balance at V: settlement
    // must appear atomic to readers that need the root version paired with the amount.
    let (balance, version) =
        AccountFundsRead::get_consistent_latest_account_amount_and_version(&*cache, &account_id);
    assert_eq!(version, v);
    assert_eq!(balance, expected_balance as u128);
}

#[tokio::test]
async fn test_backpressure_cleared_at_end_of_epoch() {
    telemetry_subscribers::init_for_testing();
    let mut s = Scenario::new(None, Arc::new(AtomicU32::new(0))).await;
    let mut config = ExecutionCacheConfig::default();
    let ExecutionCacheConfig::WritebackCache {
        backpressure_threshold,
        ..
    } = &mut config
    else {
        unreachable!("default config is a writeback cache");
    };
    *backpressure_threshold = Some(0);
    let manager = BackpressureManager::new_for_tests();
    s.cache = Arc::new(WritebackCache::new(
        &config,
        s.store.clone(),
        s.cache.metrics.clone(),
        manager.clone(),
    ));
    let subscriber = manager.subscribe();

    s.with_created(&[1, 2]);
    s.do_tx().await;
    assert!(subscriber.is_backpressure_active());

    s.clear_state_end_of_epoch();
    assert!(!subscriber.is_backpressure_active());
}

#[tokio::test]
async fn test_committed_cache_ignores_dirty_writes() {
    telemetry_subscribers::init_for_testing();
    let mut s = Scenario::new(None, Arc::new(AtomicU32::new(0))).await;

    // Commit tx1: obj 1 (v1), obj 2 (v1). `SUI_FRAMEWORK_PACKAGE_ID` is already committed in
    // genesis.
    s.with_created(&[1, 2]);
    let tx1 = s.do_tx().await;
    s.commit(tx1).await.unwrap();

    let id1 = s.obj_id(1);
    let id2 = s.obj_id(2);
    let pkg3 = sui_types::SUI_FRAMEWORK_PACKAGE_ID;
    let committed_obj1 = s.cache.get_object(&id1).unwrap();
    let committed_obj2 = s.cache.get_object(&id2).unwrap();
    let committed_pkg3 = s.cache.get_package_object(&pkg3).unwrap().unwrap();
    let v1 = committed_obj1.version();

    // Execute tx2 without committing: mutate obj 1 (v2) + received marker, delete obj 2 (v2),
    // create dirty obj 4 (v1) and dirty pkg 5 (v1).
    s.with_mutated(&[1]);
    s.with_received(&[1]);
    s.with_deleted(&[2]);
    s.with_created(&[4]);
    s.with_packages(&[5]);
    let tx2 = s.do_tx().await;

    let id4 = s.obj_id(4);
    let pkg5 = s.obj_id(5);
    let v2 = v1.next();
    let full_id1 = committed_obj1.full_id();

    let committed = CommittedCache::new(s.cache.clone());
    let committed_read: &dyn ObjectCacheRead = &committed;

    // Live WritebackCache sees dirty tx2.
    assert_eq!(s.cache.get_object(&id1).unwrap().version(), v2);
    assert!(s.cache.get_object(&id2).is_none());
    assert!(s.cache.get_object(&id4).is_some());
    assert!(s.cache.get_package_object(&pkg5).unwrap().is_some());
    assert_eq!(
        s.cache
            .get_marker_value(FullObjectKey::new(full_id1, v2), 1),
        Some(MarkerValue::Received)
    );

    // CommittedCache sees only tx1 across every read surface.
    assert_eq!(committed_read.get_object(&id1).unwrap().version(), v1);
    assert_eq!(committed_read.get_object(&id2).unwrap().version(), v1);
    assert!(committed_read.get_object(&id4).is_none());
    assert_eq!(
        committed_read
            .get_object_by_key(&id1, v1)
            .unwrap()
            .version(),
        v1
    );
    assert!(committed_read.get_object_by_key(&id1, v2).is_none());
    assert!(committed_read.get_object_by_key(&id4, v1).is_none());
    let multi = committed_read.multi_get_objects_by_key(&[
        ObjectKey(id1, v1),
        ObjectKey(id1, v2),
        ObjectKey(id4, v1),
    ]);
    assert!(multi[0].is_some());
    assert!(multi[1].is_none());
    assert!(multi[2].is_none());
    assert!(committed_read.object_exists_by_key(&id1, v1));
    assert!(!committed_read.object_exists_by_key(&id1, v2));
    assert_eq!(
        committed_read.multi_object_exists_by_key(&[ObjectKey(id1, v1), ObjectKey(id1, v2)]),
        vec![true, false]
    );
    assert_eq!(
        committed_read.get_latest_object_ref_or_tombstone(id1),
        Some(committed_obj1.compute_object_reference())
    );
    assert_eq!(
        committed_read.get_latest_object_ref_or_tombstone(id2),
        Some(committed_obj2.compute_object_reference())
    );
    assert!(
        committed_read
            .get_latest_object_ref_or_tombstone(id4)
            .is_none()
    );
    assert_eq!(
        committed_read
            .get_latest_object_or_tombstone(id1)
            .unwrap()
            .0,
        ObjectKey(id1, v1)
    );
    assert_eq!(
        committed_read
            .get_latest_object_or_tombstone(id2)
            .unwrap()
            .0,
        ObjectKey(id2, v1)
    );
    assert!(committed_read.get_latest_object_or_tombstone(id4).is_none());
    assert_eq!(
        committed_read
            .find_object_lt_or_eq_version(id1, v2)
            .unwrap()
            .version(),
        v1
    );
    assert_eq!(
        committed_read
            .find_object_lt_or_eq_version(id2, v2)
            .unwrap()
            .version(),
        v1
    );
    assert!(
        committed_read
            .find_object_lt_or_eq_version(id4, v2)
            .is_none()
    );
    let found1 = committed_read
        .find_object_or_tombstone_lt_or_eq_version_unlocked(id1, v2)
        .unwrap();
    assert!(found1.committed);
    assert!(matches!(&found1.entry, ObjectOrTombstone::Object(o) if o.version() == v1));
    assert!(
        committed_read
            .find_object_or_tombstone_lt_or_eq_version_unlocked(id4, v2)
            .is_none()
    );
    assert_eq!(
        committed_read
            .get_package_object(&pkg3)
            .unwrap()
            .unwrap()
            .object()
            .digest(),
        committed_pkg3.object().digest()
    );
    assert!(committed_read.get_package_object(&pkg5).unwrap().is_none());
    assert!(
        committed_read
            .get_marker_value(FullObjectKey::new(full_id1, v2), 1)
            .is_none()
    );
    assert!(committed_read.get_latest_marker(full_id1, 1).is_none());
    assert_eq!(
        committed_read._get_live_objref(id1).unwrap(),
        committed_obj1.compute_object_reference()
    );
    assert!(committed_read._get_live_objref(id4).is_err());

    // Implicitly read system object: dirty Clock update is invisible to CommittedCache and never
    // blocks.
    let clock = s.cache.get_object(&sui_types::SUI_CLOCK_OBJECT_ID).unwrap();
    let clock_v = clock.version();
    let dirty_clock = Scenario::inc_version_by(clock.clone(), 1);
    let dirty_clock_v = dirty_clock.version();
    s.cache.write_object_entry(
        &sui_types::SUI_CLOCK_OBJECT_ID,
        dirty_clock_v,
        dirty_clock.into(),
    );
    assert_eq!(
        committed
            .load_implicitly_read_system_object(
                &sui_types::SUI_CLOCK_OBJECT_ID,
                ConsensusObjectVersion {
                    initial_shared_version: clock_v,
                    version: clock_v,
                },
            )
            .unwrap()
            .version(),
        clock_v
    );
    assert!(
        committed
            .load_implicitly_read_system_object(
                &sui_types::SUI_CLOCK_OBJECT_ID,
                ConsensusObjectVersion {
                    initial_shared_version: clock_v,
                    version: dirty_clock_v,
                },
            )
            .is_none()
    );
    // Clean up synthetic dirty clock entry before committing tx2.
    s.cache
        .dirty
        .objects
        .remove(&sui_types::SUI_CLOCK_OBJECT_ID);
    s.cache
        .object_by_id_cache
        .invalidate(&sui_types::SUI_CLOCK_OBJECT_ID);

    // Committed slow-path reads must not have overwritten dirty entries in shared caches.
    assert_eq!(
        s.cache
            .object_by_id_cache
            .get(&id1)
            .unwrap()
            .lock()
            .version(),
        Some(v2)
    );
    assert!(s.cache.packages.contains_key(&pkg5));

    // Once tx2 commits, CommittedCache immediately sees tx2's outputs.
    s.commit(tx2).await.unwrap();
    assert_eq!(committed_read.get_object(&id1).unwrap().version(), v2);
    assert!(committed_read.get_object(&id2).is_none());
    assert!(committed_read.get_object(&id4).is_some());
    assert!(committed_read.get_package_object(&pkg5).unwrap().is_some());
    assert_eq!(
        committed_read.get_marker_value(FullObjectKey::new(full_id1, v2), 1),
        Some(MarkerValue::Received)
    );
    assert_eq!(
        committed_read.get_latest_marker(full_id1, 1),
        Some((v2, MarkerValue::Received))
    );
}

#[tokio::test]
async fn test_committed_cache_account_funds_ignores_dirty_settlement() {
    use sui_types::balance::Balance;
    use sui_types::gas_coin::GAS;

    telemetry_subscribers::init_for_testing();
    let mut s = Scenario::new(None, Arc::new(AtomicU32::new(0))).await;
    let committed = CommittedCache::new(s.cache.clone());

    let v10 = SequenceNumber::from_u64(10);
    let root_v10 = Object::with_id_owner_version_for_testing(
        SUI_ACCUMULATOR_ROOT_OBJECT_ID,
        v10,
        Owner::Shared {
            initial_shared_version: SequenceNumber::from_u64(1),
        },
    );
    let (owner, _) = deterministic_random_account_key();
    let balance_type_tag: sui_types::TypeTag = Balance::type_(GAS::type_tag()).into();
    let account_v10 = AccumulatorValue::create_for_testing(owner, balance_type_tag.clone(), 1_000);
    let account_id = AccumulatorValue::get_field_id(owner, &balance_type_tag).unwrap();
    let mut account_inner = account_v10.into_inner();
    account_inner
        .data
        .try_as_move_mut()
        .unwrap()
        .increment_version_to(v10);
    let account_v10: Object = account_inner.into();

    // Commit root and account at v10.
    s.outputs
        .written
        .insert(SUI_ACCUMULATOR_ROOT_OBJECT_ID, root_v10);
    s.outputs.written.insert(*account_id.inner(), account_v10);
    let tx1 = s.do_tx().await;
    s.commit(tx1).await.unwrap();

    // Write dirty settlement at v11 (root bumped and account deleted), uncommitted.
    let v11 = v10.next();
    let root_v11 = Object::with_id_owner_version_for_testing(
        SUI_ACCUMULATOR_ROOT_OBJECT_ID,
        v11,
        Owner::Shared {
            initial_shared_version: SequenceNumber::from_u64(1),
        },
    );
    s.cache
        .write_object_entry(&SUI_ACCUMULATOR_ROOT_OBJECT_ID, v11, root_v11.into());
    s.cache
        .write_object_entry(account_id.inner(), v11, ObjectEntry::Deleted);

    // Live sees v11 (0); CommittedCache sees committed v10 (1_000).
    assert_eq!(
        AccountFundsRead::get_consistent_latest_account_amount_and_version(&*s.cache, &account_id),
        (0, v11)
    );
    assert_eq!(
        AccountFundsRead::get_consistent_latest_account_amount_and_version(&committed, &account_id),
        (1_000, v10)
    );
}

#[tokio::test]
async fn test_committed_cache_stage5_torn_flush_reads_store() {
    telemetry_subscribers::init_for_testing();
    let mut s = Scenario::new(None, Arc::new(AtomicU32::new(0))).await;

    // Commit parent (1) and child (2) at v1 so `cached.object_cache` holds v1.
    s.with_created(&[1, 2]);
    let tx1 = s.do_tx().await;
    s.commit(tx1).await.unwrap();

    let parent_id = s.obj_id(1);
    let child_id = s.obj_id(2);
    let v1 = s.cache.get_object(&child_id).unwrap().version();

    // Execute tx2 mutating both to v2, then write ONLY the DB batch without flushing
    // `dirty.objects` -> `cached.object_cache`. This reproduces the stage-5 window where `store`
    // already holds v2, `dirty.objects` still holds v2, and `cached.object_cache` holds only v1.
    s.with_mutated(&[1, 2]);
    let tx2 = s.do_tx().await;
    let v2 = v1.next();
    let batch = s.cache().build_db_batch(1, &[tx2]);
    batch.1.write().unwrap();

    let committed = CommittedCache::new(s.cache.clone());
    let committed_read: &dyn ObjectCacheRead = &committed;

    // `CommittedCache` must see v2 from `store` — never stale v1 from `cached.object_cache`
    // and never a false `NegativeHit` for v2 from `cached.object_cache`.
    assert_eq!(committed_read.get_object(&parent_id).unwrap().version(), v2);
    assert_eq!(committed_read.get_object(&child_id).unwrap().version(), v2);
    assert_eq!(
        committed_read
            .get_object_by_key(&child_id, v2)
            .unwrap()
            .version(),
        v2
    );
    assert!(committed_read.object_exists_by_key(&child_id, v2));
    assert_eq!(
        committed_read
            .find_object_lt_or_eq_version(child_id, v2)
            .unwrap()
            .version(),
        v2
    );
    assert_eq!(
        committed_read
            .get_latest_object_or_tombstone(child_id)
            .unwrap()
            .0,
        ObjectKey(child_id, v2)
    );
    // Exact hit for committed v1 still works from `cached.object_cache`.
    assert_eq!(
        committed_read
            .get_object_by_key(&child_id, v1)
            .unwrap()
            .version(),
        v1
    );
}

#[tokio::test]
async fn test_committed_cache_end_of_epoch_revert_and_live_race() {
    telemetry_subscribers::init_for_testing();
    let mut s = Scenario::new(None, Arc::new(AtomicU32::new(0))).await;

    // Commit obj 1 (v1); `SUI_FRAMEWORK_PACKAGE_ID` is already committed in genesis.
    s.with_created(&[1, 5]);
    let tx1 = s.do_tx().await;
    s.commit(tx1).await.unwrap();

    let id1 = s.obj_id(1);
    let id5 = s.obj_id(5);
    let pkg2 = sui_types::SUI_FRAMEWORK_PACKAGE_ID;
    let v1 = s.cache.get_object(&id1).unwrap().version();
    let v5 = s.cache.get_object(&id5).unwrap().version();
    // Dirty writes to be reverted at end of epoch: obj 1 -> v2, new obj 3, new pkg 4.
    s.with_mutated(&[1]);
    s.with_created(&[3]);
    s.with_packages(&[4]);
    let _tx2 = s.do_tx().await;
    let id3 = s.obj_id(3);
    let pkg4 = s.obj_id(4);

    // Evict shared caches to exercise the miss paths on dirty entries.
    s.cache.object_by_id_cache.invalidate(&id1);
    s.cache.object_by_id_cache.invalidate(&id3);
    s.cache.packages.invalidate(&pkg4);

    // Live `find_object_lt_or_eq_version` and `get_package_object` must serve dirty entries
    // WITHOUT re-inserting them into `object_by_id_cache` or `packages` via read tickets.
    assert_eq!(
        s.cache
            .find_object_lt_or_eq_version(id1, v1)
            .unwrap()
            .version(),
        v1
    );
    assert!(!s.cache.object_by_id_cache.contains_key(&id1));
    assert!(s.cache.get_package_object(&pkg4).unwrap().is_some());
    assert!(!s.cache.packages.contains_key(&pkg4));

    // Plant entries in shared caches for keys absent from `dirty.objects`, then simulate an
    // in-flight revert (odd `revert_generation`): `CommittedCache` must bypass both
    // `object_by_id_cache` and `packages` and read committed state from `store`.
    let committed = CommittedCache::new(s.cache.clone());
    let committed_read: &dyn ObjectCacheRead = &committed;
    assert!(!s.cache.dirty.objects.contains_key(&id5));
    assert!(!s.cache.dirty.objects.contains_key(&pkg2));
    s.cache
        .object_by_id_cache
        .insert(
            &id5,
            LatestObjectCacheEntry::Object(v5.next(), ObjectEntry::Deleted),
            Ticket::Write,
        )
        .ok();
    let dirty_pkg4_obj = s.cache.get_package_object(&pkg4).unwrap().unwrap();
    s.cache
        .packages
        .insert(&pkg2, dirty_pkg4_obj, Ticket::Write)
        .ok();
    s.cache
        .revert_generation
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(committed_read.get_object(&id5).unwrap().version(), v5);
    assert_eq!(
        committed_read
            .find_object_lt_or_eq_version(id5, v5.next())
            .unwrap()
            .version(),
        v5
    );
    assert_eq!(
        committed_read
            .get_package_object(&pkg2)
            .unwrap()
            .unwrap()
            .object()
            .id(),
        pkg2
    );
    s.cache
        .revert_generation
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    s.cache.object_by_id_cache.invalidate(&id5);
    s.cache.packages.invalidate(&pkg2);
    // End-of-epoch clear reverts dirty state and invalidates shared caches cleanly.
    s.clear_state_end_of_epoch();
    assert_eq!(
        s.cache
            .revert_generation
            .load(std::sync::atomic::Ordering::Acquire)
            & 1,
        0
    );
    assert!(!s.cache.object_by_id_cache.contains_key(&id1));
    assert!(!s.cache.object_by_id_cache.contains_key(&id3));
    assert!(!s.cache.packages.contains_key(&pkg4));
    assert_eq!(committed_read.get_object(&id1).unwrap().version(), v1);
    assert_eq!(s.cache.get_object(&id1).unwrap().version(), v1);
    assert!(committed_read.get_object(&id3).is_none());
    assert!(s.cache.get_object(&id3).is_none());
    assert!(committed_read.get_package_object(&pkg2).unwrap().is_some());
    assert!(committed_read.get_package_object(&pkg4).unwrap().is_none());
    assert!(s.cache.get_package_object(&pkg4).unwrap().is_none());
}

#[tokio::test]
async fn test_committed_cache_cold_miss_warms_caches() {
    telemetry_subscribers::init_for_testing();
    let mut s = Scenario::new(None, Arc::new(AtomicU32::new(0))).await;

    s.with_created(&[1]);
    s.with_packages(&[2]);
    let tx1 = s.do_tx().await;
    s.commit(tx1).await.unwrap();
    s.evict_caches();

    let id1 = s.obj_id(1);
    let pkg2 = s.obj_id(2);
    let committed = CommittedCache::new(s.cache.clone());
    let committed_read: &dyn ObjectCacheRead = &committed;

    assert!(!s.cache.object_by_id_cache.contains_key(&id1));
    assert!(!s.cache.packages.contains_key(&pkg2));

    assert!(committed_read.get_object(&id1).is_some());
    assert!(committed_read.get_package_object(&pkg2).unwrap().is_some());
    assert!(s.cache.object_by_id_cache.contains_key(&id1));
    assert!(s.cache.packages.contains_key(&pkg2));
}

#[tokio::test]
async fn test_committed_cache_dirty_tombstone_bypass_then_prune_does_not_fatal() {
    use typed_store::Map;

    telemetry_subscribers::init_for_testing();
    let mut s = Scenario::new(None, Arc::new(AtomicU32::new(0))).await;

    s.with_created(&[1]);
    let tx1 = s.do_tx().await;
    s.commit(tx1).await.unwrap();

    let id1 = s.obj_id(1);
    let v1 = s.cache.get_object(&id1).unwrap().version();

    // Write a dirty deletion at v2, populating both `dirty.objects` and `object_by_id_cache`.
    s.with_deleted(&[1]);
    let tx2 = s.do_tx().await;
    let v2 = v1.next();
    assert!(s.cache.dirty.objects.contains_key(&id1));
    assert!(s.cache.object_by_id_cache.contains_key(&id1));

    // Capture generation and ticket while `id1` has a dirty tombstone in `object_by_id_cache`,
    // then commit `tx2` (flushing `dirty.objects` while leaving the tombstone in
    // `object_by_id_cache`) and prune all versions of `id1` from `perpetual_tables`.
    let g1 = s
        .cache
        .revert_generation
        .load(std::sync::atomic::Ordering::Acquire);
    let (cache_result, is_cold_miss) =
        s.cache
            .get_object_entry_by_id_cache_only_committed("object_latest", &id1, g1);
    assert!(matches!(cache_result, CacheResult::Miss));
    assert!(
        !is_cold_miss,
        "bypassing an existing dirty entry must not be classified as a cold miss"
    );

    s.commit(tx2).await.unwrap();
    s.store
        .perpetual_tables
        .objects
        .remove(&ObjectKey(id1, v1))
        .unwrap();
    s.store
        .perpetual_tables
        .objects
        .remove(&ObjectKey(id1, v2))
        .unwrap();

    // Committed read after commit + prune still sees the cached tombstone (not `NonExistent`) and
    // does not overwrite it or trip `debug_fatal!("entry is newer than value")`.
    let committed = CommittedCache::new(s.cache.clone());
    assert!(ObjectCacheRead::get_object(&committed, &id1).is_none());
}

#[tokio::test]
async fn test_highest_committed_checkpoint_monotonic_on_restart_and_snapshot_floor() {
    use crate::checkpoints::CheckpointStore;
    use crate::epoch::committee_store::CommitteeStore;
    use crate::execution_cache::ExecutionCacheTraitPointers;
    use crate::storage::RocksDbStore;

    telemetry_subscribers::init_for_testing();
    let mut s = Scenario::new(None, Arc::new(AtomicU32::new(0))).await;
    let checkpoint_store = CheckpointStore::new_for_tests();
    let (committee, _) = sui_types::committee::Committee::new_simple_test_committee_of_size(1);
    let committee_store = Arc::new(CommitteeStore::new_for_testing(&committee));

    // Formal snapshot restore / legacy DB: `highest_committed_checkpoint` is `None` in
    // `perpetual_tables`, while `CheckpointStore` has `highest_executed = 5`. `RocksDbStore`
    // must floor at the in-memory `highest_executed` rather than returning 0.
    assert!(
        s.store
            .perpetual_tables
            .get_highest_committed_checkpoint()
            .unwrap()
            .is_none()
    );
    let genesis_summary = sui_types::messages_checkpoint::CheckpointSummary::new(
        &sui_protocol_config::ProtocolConfig::get_for_max_version_UNSAFE(),
        0,
        5,
        0,
        &sui_types::messages_checkpoint::CheckpointContents::new_with_digests_only_for_tests(
            vec![],
        ),
        None,
        Default::default(),
        None,
        0,
        vec![],
        vec![],
    );
    let verified_cp5 = sui_types::messages_checkpoint::VerifiedCheckpoint::new_unchecked(
        sui_types::messages_checkpoint::CertifiedCheckpointSummary::new_from_data_and_sig(
            genesis_summary,
            sui_types::crypto::AuthorityStrongQuorumSignInfo {
                epoch: 0,
                signature: Default::default(),
                signers_map: Default::default(),
            },
        ),
    );
    checkpoint_store
        .update_highest_executed_checkpoint(&verified_cp5)
        .unwrap();
    let pointers = ExecutionCacheTraitPointers::new(s.cache.clone());
    let rocks = RocksDbStore::new(pointers, committee_store.clone(), checkpoint_store.clone());
    assert_eq!(s.cache.highest_committed_checkpoint(), 0);
    assert_eq!(rocks.get_highest_committed_checkpoint(), 5);

    // Commit checkpoint 10 via `set_highest_committed_checkpoint_in_batch` +
    // `commit_transaction_outputs`: raises in-memory and persisted `H_commit` to 10.
    s.with_created(&[1]);
    let tx1 = s.do_tx().await;
    let mut batch = s.cache().build_db_batch(1, &[tx1]);
    s.cache()
        .set_highest_committed_checkpoint_in_batch(&mut batch, 10);
    s.cache().commit_transaction_outputs(1, batch, &[tx1]);
    assert_eq!(s.cache.highest_committed_checkpoint(), 10);
    assert_eq!(rocks.get_highest_committed_checkpoint(), 10);

    // Simulate unclean restart (`A = 5 < H_commit = 10`): freshly constructed `WritebackCache`
    // seeds `H_commit` from `perpetual_tables` (10), and re-executing checkpoint 8 never lowers
    // `H_commit`.
    let restarted_cache = Arc::new(WritebackCache::new_for_tests(s.store.clone()));
    assert_eq!(restarted_cache.highest_committed_checkpoint(), 10);
    let restarted_rocks = RocksDbStore::new(
        ExecutionCacheTraitPointers::new(restarted_cache.clone()),
        committee_store,
        checkpoint_store,
    );
    assert_eq!(restarted_rocks.get_highest_committed_checkpoint(), 10);

    s.cache = restarted_cache.clone();
    s.with_created(&[2]);
    let tx2 = s.do_tx().await;
    let mut replay_batch = restarted_cache.build_db_batch(1, &[tx2]);
    restarted_cache.set_highest_committed_checkpoint_in_batch(&mut replay_batch, 8);
    restarted_cache.commit_transaction_outputs(1, replay_batch, &[tx2]);
    assert_eq!(restarted_cache.highest_committed_checkpoint(), 10);
    assert_eq!(
        s.store
            .perpetual_tables
            .get_highest_committed_checkpoint()
            .unwrap(),
        Some(10)
    );
}
