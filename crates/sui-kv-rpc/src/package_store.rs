// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::sync::Arc;

use move_core_types::account_address::AccountAddress;
use sui_kvstore::{BigTableClient, KeyValueStoreReader};
use sui_package_resolver::Package;
use sui_package_resolver::PackageStore;
use sui_package_resolver::Resolver;
use sui_package_resolver::error::Error;
use sui_types::base_types::{ObjectID, SequenceNumber};
use sui_types::full_checkpoint_content::ObjectSet;
use sui_types::object::Object;
use tracing::warn;

use crate::PackageResolver;

const STORE: &str = "BigTable";

/// Loads each package as the newest version at its storage ID.
pub struct BigTablePackageStore {
    client: BigTableClient,
    /// Read packages from the `objects_v2` table rather than `objects` (see
    /// [`crate::AlphaFeatures::objects_v2`]).
    objects_v2: bool,
}

impl BigTablePackageStore {
    pub fn new(client: BigTableClient, objects_v2: bool) -> Self {
        Self { client, objects_v2 }
    }

    async fn latest_object(&self, id: ObjectID) -> anyhow::Result<Option<Object>> {
        let mut client = self.client.clone();
        if self.objects_v2 {
            let newest = client
                .get_newest_object_v2(id, SequenceNumber::MAX, None, true)
                .await?;
            return Ok(newest.and_then(|(_, row)| row.row.into_live()));
        }
        client.get_latest_object(&id).await
    }
}

#[async_trait::async_trait]
impl PackageStore for BigTablePackageStore {
    async fn fetch(&self, id: AccountAddress) -> sui_package_resolver::Result<Arc<Package>> {
        let object = self
            .latest_object(ObjectID::from(id))
            .await
            .map_err(|e| Error::Store {
                store: STORE,
                error: e.to_string(),
            })?
            .ok_or(Error::PackageNotFound(id))?;
        let package = object
            .data
            .try_as_package()
            .ok_or(Error::NotAPackage(object.id().into()))?;
        Ok(Arc::new(Package::read_from_package(package)?))
    }
}

/// The packages among a transaction's own objects, ahead of a backing store. A transaction that
/// publishes or upgrades a package emits events and writes objects whose types it defines, and
/// they render before any indexed checkpoint holds the package.
struct OverlayPackageStore {
    overlay: HashMap<AccountAddress, Arc<Package>>,
    backing: Arc<dyn PackageStore>,
}

#[async_trait::async_trait]
impl PackageStore for OverlayPackageStore {
    async fn fetch(&self, id: AccountAddress) -> sui_package_resolver::Result<Arc<Package>> {
        match self.overlay.get(&id) {
            Some(package) => Ok(package.clone()),
            None => self.backing.fetch(id).await,
        }
    }
}

/// A resolver that finds the packages among `objects` before it reads `backing`. A package with
/// several versions in `objects` resolves to the latest, as on a fullnode.
pub(crate) fn overlay_resolver(
    objects: &ObjectSet,
    backing: Arc<dyn PackageStore>,
) -> PackageResolver {
    let mut overlay = HashMap::new();
    // `ObjectSet` iterates in (id, version) order, so a later version replaces an earlier one.
    for object in objects.iter() {
        let Some(package) = object.data.try_as_package() else {
            continue;
        };
        match Package::read_from_package(package) {
            Ok(read) => {
                overlay.insert(AccountAddress::from(object.id()), Arc::new(read));
            }
            // Validators executed the transaction, so its packages are well formed. A package
            // that still fails to read is left to the backing store, as if it were not in the
            // transaction.
            Err(error) => warn!(
                package_id = %object.id(),
                "failed to read a package in an executed transaction's objects: {error}"
            ),
        }
    }
    let store: Arc<dyn PackageStore> = Arc::new(OverlayPackageStore { overlay, backing });
    Arc::new(Resolver::new(store))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use move_binary_format::file_format::basic_test_module;
    use sui_protocol_config::ProtocolConfig;
    use sui_types::digests::TransactionDigest;
    use sui_types::object::Object;

    use super::*;

    /// A package at `id` whose module `DUMMY` defines `struct Bar { x: u64 }`.
    fn package(id: u8) -> Object {
        let mut module = basic_test_module();
        module.address_identifiers[0] = AccountAddress::from(ObjectID::from_single_byte(id));
        Object::new_package(
            &[module],
            TransactionDigest::genesis_marker(),
            &ProtocolConfig::get_for_max_version_UNSAFE(),
            [],
        )
        .expect("build the package")
    }

    /// A store that holds `packages` and records each id it is asked for.
    struct RecordingStore {
        packages: HashMap<AccountAddress, Arc<Package>>,
        fetched: Mutex<Vec<AccountAddress>>,
    }

    #[async_trait::async_trait]
    impl PackageStore for RecordingStore {
        async fn fetch(&self, id: AccountAddress) -> sui_package_resolver::Result<Arc<Package>> {
            self.fetched.lock().unwrap().push(id);
            self.packages
                .get(&id)
                .cloned()
                .ok_or(Error::PackageNotFound(id))
        }
    }

    /// A package among the transaction's objects resolves without the backing store, and any
    /// other package resolves from the backing store.
    #[tokio::test]
    async fn resolves_the_transactions_packages_before_the_backing_store() {
        let published = package(0xAA);
        let indexed = package(0xBB);
        let mut objects = ObjectSet::default();
        objects.insert(published.clone());
        objects.insert(Object::immutable_with_id_for_testing(ObjectID::random()));
        let backing = Arc::new(RecordingStore {
            packages: HashMap::from([(
                AccountAddress::from(indexed.id()),
                Arc::new(Package::read_from_object(&indexed).unwrap()),
            )]),
            fetched: Mutex::new(vec![]),
        });
        let resolver = overlay_resolver(&objects, backing.clone());

        for package in [&published, &indexed] {
            let layout = resolver
                .type_layout(
                    format!("{}::DUMMY::Bar", package.id())
                        .parse()
                        .expect("parse the type"),
                )
                .await
                .unwrap_or_else(|e| panic!("resolve the type of {}: {e}", package.id()));
            assert!(layout.to_string().contains("x: u64"), "{layout}");
        }
        assert_eq!(
            *backing.fetched.lock().unwrap(),
            [AccountAddress::from(indexed.id())]
        );
    }
}
