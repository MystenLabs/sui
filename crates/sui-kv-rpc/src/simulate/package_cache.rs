// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! A process-wide cache of the user packages that simulations load, shared by every request.
//!
//! A user package never changes, because an upgrade publishes a new package at a new ID, and it
//! is never removed. The cache keeps each user package with the lowest checkpoint at which a
//! request found it, and serves it only to requests at or above that checkpoint, which see it too.
//! A request below it reads the package from BigTable at its own checkpoint, so that it never sees
//! a package without the rest of the checkpoint that published it: the package's dependencies, its
//! `UpgradeCap`, and the objects its `init` created.
//!
//! A system package changes in place at an epoch boundary. The snapshot resolves it through
//! the Bigtable client's latest-object path, which can reuse contents by exact version.

use moka::ops::compute::Op;
use moka::sync::Cache;
use sui_types::base_types::ObjectID;
use sui_types::is_system_package;
use sui_types::messages_checkpoint::CheckpointSequenceNumber;
use sui_types::object::Object;
use sui_types::storage::PackageObject;

pub(crate) struct PackageCache {
    packages: Cache<ObjectID, CachedPackage>,
}

#[derive(Clone)]
struct CachedPackage {
    package: PackageObject,
    /// A checkpoint at which the package existed.
    found_at: CheckpointSequenceNumber,
}

impl PackageCache {
    /// A cache that holds packages whose modules total about `max_bytes`.
    pub(crate) fn new(max_bytes: u64) -> Self {
        Self {
            packages: Cache::builder()
                .max_capacity(max_bytes)
                .weigher(|_, cached: &CachedPackage| {
                    u32::try_from(cached.package.move_package().size()).unwrap_or(u32::MAX)
                })
                .build(),
        }
    }

    /// The user package `id`, if a request at or below `checkpoint` found it. `None` for a system
    /// package.
    pub(crate) fn user(
        &self,
        id: ObjectID,
        checkpoint: CheckpointSequenceNumber,
    ) -> Option<PackageObject> {
        if is_system_package(id) {
            return None;
        }
        self.packages
            .get(&id)
            .filter(|cached| cached.found_at <= checkpoint)
            .map(|cached| cached.package)
    }

    /// Keep the lowest checkpoint at which a request found `object` if it is a user package.
    pub(crate) fn insert(&self, object: &Object, checkpoint: CheckpointSequenceNumber) {
        if !object.is_package() || is_system_package(object.id()) {
            return;
        }
        let cached = CachedPackage {
            package: PackageObject::new(object.clone()),
            found_at: checkpoint,
        };
        // Concurrent requests that find the same package compare their checkpoints one at a time.
        self.packages
            .entry(object.id())
            .and_compute_with(|existing| match existing {
                Some(existing) if existing.value().found_at <= checkpoint => Op::Nop,
                _ => Op::Put(cached),
            });
    }
}
