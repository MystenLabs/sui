// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use move_core_types::account_address::AccountAddress;
use sui_kvstore::{BigTableClient, KeyValueStoreReader};
use sui_package_resolver::Package;
use sui_package_resolver::PackageStore;
use sui_package_resolver::error::Error;
use sui_types::base_types::{ObjectID, SequenceNumber};
use sui_types::object::Object;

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
