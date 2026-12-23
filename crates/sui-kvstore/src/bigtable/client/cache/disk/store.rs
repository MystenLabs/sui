// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use super::directory::{Directory, Locator, MAX_RECORD};
use super::{Metrics, Row, record, record_len};
use crate::DiskCacheConfig;
use crate::bigtable::client::cache::Stats;

const WRITE_BYTES: usize = 16 << 20;
const WRITE_QUEUE: usize = 256;
const READ_BYTES: usize = 8 << 20;
pub(in crate::bigtable::client::cache) const READS: usize = 32;

use super::IndexHash;

/// Only clients own senders. Dropping the last client closes the queue even
/// while the writer or an abandoned blocking read still owns the file.
pub(in crate::bigtable::client::cache) struct Store {
    storage: Arc<Storage>,
    writer: SyncSender<Write>,
    write_bytes: Arc<Semaphore>,
}

#[cfg(test)]
type Gate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

struct Storage {
    #[cfg(test)]
    gate: Mutex<Option<Gate>>,
    file: OnceLock<File>,
    capacity: u64,
    directory: Mutex<Directory<()>>,
    hash: IndexHash,
    checksum: RandomState,
    flights: Mutex<HashMap<u64, Flight>>,
    read_bytes: Arc<Semaphore>,
    metrics: Metrics,
}

struct Write {
    namespace: Bytes,
    row: Arc<Row>,
    len: usize,
    _charge: OwnedSemaphorePermit,
}

struct Flight {
    namespace: Bytes,
    key: Bytes,
    result: watch::Sender<Option<Arc<Row>>>,
}

pub(in crate::bigtable::client::cache) struct Load(watch::Receiver<Option<Arc<Row>>>);

impl Load {
    pub(in crate::bigtable::client::cache) async fn receive(mut self) -> Option<Arc<Row>> {
        self.0.changed().await.ok()?;
        self.0.borrow_and_update().clone()
    }
}

/// The blocking closure owns cleanup, including when its runtime discards it
/// before polling. Neither timing out nor dropping a subscriber frees capacity.
struct Read {
    storage: Arc<Storage>,
    locator: Locator,
    row: Option<Arc<Row>>,
    _charge: OwnedSemaphorePermit,
}

impl Drop for Read {
    fn drop(&mut self) {
        let flight = self
            .storage
            .flights
            .lock()
            .remove(&self.locator.position())
            .unwrap();
        if let Some(row) = self.row.take() {
            let _ = flight.result.send(Some(row));
        }
        self.storage
            .metrics
            .add("read_bytes", -(self.locator.len() as i64));
    }
}

impl Store {
    pub(super) fn new(config: DiskCacheConfig, metrics: Metrics) -> anyhow::Result<Self> {
        let capacity = config.capacity_bytes;
        let directory = Directory::new(capacity, config.index_capacity_bytes, &metrics)?;
        let storage = Arc::new(Storage {
            #[cfg(test)]
            gate: Mutex::new(None),
            capacity,
            file: OnceLock::new(),
            directory: Mutex::new(directory),
            hash: IndexHash::default(),
            checksum: RandomState::new(),
            flights: Mutex::default(),
            read_bytes: Arc::new(Semaphore::new(READ_BYTES)),
            metrics,
        });
        let path = config.path.unwrap();
        let (writer, receiver) = sync_channel(WRITE_QUEUE);
        let worker = storage.clone();
        // A stuck mount must not delay client construction or Bigtable reads.
        if let Err(error) = std::thread::Builder::new()
            .name("kv-cache-writer".into())
            .spawn(move || match open(&path, capacity) {
                Ok(file) => {
                    let file = worker.file.get_or_init(|| file);
                    worker.metrics.set("ready", 1);
                    worker.write_loop(file, receiver);
                }
                Err(error) => {
                    worker.metrics.count("open_errors", 1);
                    tracing::warn!(%error, path = %path.display(), "Disk cache unavailable");
                }
            })
        {
            storage.metrics.count("open_errors", 1);
            tracing::warn!(%error, "Cannot start disk cache writer");
        }
        Ok(Self {
            storage,
            writer,
            write_bytes: Arc::new(Semaphore::new(WRITE_BYTES)),
        })
    }

    pub(super) fn admit(&self, namespace: &Bytes, row: &Arc<Row>) {
        let metrics = &self.storage.metrics;
        if self.storage.file.get().is_none() {
            metrics.count("write_drops", 1);
            return;
        }
        let len = record_len(namespace, row);
        if len > MAX_RECORD || len as u64 > self.storage.capacity {
            metrics.count("oversize", 1);
            return;
        }
        let bytes = row.weight() + namespace.len();
        if bytes > WRITE_BYTES {
            metrics.count("write_drops", 1);
            return;
        }
        let Ok(charge) = self
            .write_bytes
            .clone()
            .try_acquire_many_owned(bytes as u32)
        else {
            metrics.count("write_drops", 1);
            return;
        };
        metrics.add("write_bytes", bytes as i64);
        if self
            .writer
            .try_send(Write {
                namespace: namespace.clone(),
                row: row.clone(),
                len,
                _charge: charge,
            })
            .is_err()
        {
            metrics.add("write_bytes", -(bytes as i64));
            metrics.count("write_drops", 1);
        }
    }

    pub(in crate::bigtable::client::cache) fn load(
        &self,
        namespace: &Bytes,
        key: &Bytes,
        stats: &Stats,
    ) -> Option<Load> {
        let storage = &self.storage;
        let hash = storage.hash.hash_one((namespace, key));
        let locator = storage.directory.lock().lookup(hash, ())?;
        let len = locator.len();
        if namespace.len() + key.len() > len {
            return None;
        }
        let mut flights = storage.flights.lock();
        if let Some(flight) = flights.get(&locator.position()) {
            // A locator fingerprint is not an identity, even for joining I/O.
            if flight.key != *key || flight.namespace != *namespace {
                return None;
            }
            storage.metrics.count("read_joins", 1);
            return Some(Load(flight.result.subscribe()));
        }
        let charge = storage
            .read_bytes
            .clone()
            .try_acquire_many_owned(len as u32);
        let Some(charge) = charge.ok().filter(|_| flights.len() < READS) else {
            storage.metrics.count("read_drops", 1);
            return None;
        };
        let (result, receiver) = watch::channel(None);
        let key = Bytes::copy_from_slice(key);
        let namespace = namespace.clone();
        flights.insert(
            locator.position(),
            Flight {
                namespace: namespace.clone(),
                key: key.clone(),
                result,
            },
        );
        drop(flights);
        storage.metrics.add("read_bytes", len as i64);
        let mut read = Read {
            storage: storage.clone(),
            locator,
            row: None,
            _charge: charge,
        };
        let stats = stats.clone();
        tokio::task::spawn_blocking(move || {
            read.row = read.storage.read(hash, locator, &namespace, &key, &stats);
            drop(read);
        });
        Some(Load(receiver))
    }

    pub(in crate::bigtable::client::cache) fn count(&self, event: &str, amount: u64) {
        self.storage.metrics.count(event, amount);
    }
}

#[cfg(test)]
impl super::Cache {
    pub(in crate::bigtable::client::cache) fn gate_disk_read(&self) -> Gate {
        let Some(super::Disk::Serve(store)) = &self.disk else {
            panic!("serving cache required");
        };
        store.storage.pause()
    }
}

fn open(path: &Path, capacity: u64) -> io::Result<File> {
    let file = tempfile::tempfile_in(path)?;
    rustix::fs::fallocate(&file, rustix::fs::FallocateFlags::empty(), 0, capacity)?;
    Ok(file)
}

impl Storage {
    #[cfg(test)]
    fn pause(&self) -> Gate {
        let (arrived, waiting) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        *self.gate.lock() = Some((arrived, resume));
        (release, waiting)
    }

    fn read(
        &self,
        hash: u64,
        locator: Locator,
        namespace: &Bytes,
        key: &Bytes,
        stats: &Stats,
    ) -> Option<Arc<Row>> {
        let offset = locator.position() % self.capacity;
        if offset + locator.len() as u64 > self.capacity
            || self.directory.lock().lookup(hash, ()) != Some(locator)
        {
            self.metrics.count("stale", 1);
            return None;
        }
        self.metrics.count("reads", 1);
        let mut buffer = vec![0; locator.len()];
        if self.file.get()?.read_exact_at(&mut buffer, offset).is_err() {
            self.metrics.count("read_errors", 1);
            return None;
        }
        #[cfg(test)]
        let gate = self.gate.lock().take();
        #[cfg(test)]
        if let Some((arrived, resume)) = gate {
            let _ = arrived.send(());
            let _ = resume.blocking_recv();
        }
        if self.directory.lock().lookup(hash, ()) != Some(locator) {
            self.metrics.count("stale", 1);
            return None;
        }
        let row = record::decode(&buffer, &self.checksum, locator, namespace, key, stats);
        if row.is_none() {
            self.metrics.count("rejected", 1);
        }
        row
    }

    fn write_loop(&self, file: &File, receiver: Receiver<Write>) {
        let mut buffer = Vec::new();
        let mut pending = Vec::new();
        while let Ok(first) = receiver.recv() {
            for write in std::iter::once(first).chain(receiver.try_iter().take(31)) {
                let hash = self.hash.hash_one((&write.namespace, &write.row.key));
                let locator = self
                    .directory
                    .lock()
                    .reserve(hash, write.len, &self.metrics);
                if let Some(locator) = locator {
                    let offset = locator.position() % self.capacity;
                    if !pending.is_empty() && (offset == 0 || buffer.len() + write.len > MAX_RECORD)
                    {
                        self.flush(file, &buffer, &pending);
                        buffer.clear();
                        pending.clear();
                    }
                    record::encode(
                        &mut buffer,
                        &self.checksum,
                        locator,
                        &write.namespace,
                        &write.row,
                    );
                    pending.push((hash, locator));
                }
                self.metrics
                    .add("write_bytes", -(write._charge.num_permits() as i64));
            }
            if !pending.is_empty() {
                self.flush(file, &buffer, &pending);
                buffer.clear();
                pending.clear();
            }
        }
    }

    fn flush(&self, file: &File, buffer: &[u8], pending: &[(u64, Locator)]) {
        let offset = pending[0].1.position() % self.capacity;
        self.metrics.count("writes", 1);
        if file.write_all_at(buffer, offset).is_err() {
            self.metrics.count("write_errors", 1);
            return;
        }
        self.metrics.count("written_bytes", buffer.len() as u64);
        let mut directory = self.directory.lock();
        for &(hash, locator) in pending {
            directory.publish(hash, (), locator, &self.metrics);
        }
    }
}
