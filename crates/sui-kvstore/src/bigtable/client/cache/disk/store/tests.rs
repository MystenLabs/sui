// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use rand::{Rng, SeedableRng, rngs::StdRng};
use tokio::time::timeout;

use super::super::KvMetrics;
use super::*;
use crate::DiskCacheMode;

static NS: Bytes = Bytes::from_static(b"t");
const WAIT: Duration = Duration::from_secs(5);

async fn until(mut ready: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn receive(load: Load) -> Option<Arc<Row>> {
    timeout(WAIT, load.receive())
        .await
        .unwrap()
        .map(|(row, _)| row)
}

fn row(id: u16, size: usize) -> Arc<Row> {
    Row::new(
        (
            Bytes::copy_from_slice(&id.to_be_bytes()),
            vec![(Bytes::from_static(b"q"), Bytes::from(vec![id as u8; size]))],
            -i64::from(id) - 1,
        ),
        &Stats::default(),
    )
}

fn assert_exact(actual: &Row, expected: &Row) {
    assert_eq!(actual.key, expected.key);
    assert_eq!(actual.timestamp, expected.timestamp);
    assert_eq!(actual.cells, expected.cells);
}

struct Fixture {
    store: Store,
    metrics: Arc<KvMetrics>,
}

impl Fixture {
    async fn new(path: &Path, capacity_bytes: u64) -> Self {
        let config = DiskCacheConfig {
            mode: DiskCacheMode::Serve,
            path: Some(path.to_owned()),
            capacity_bytes,
            index_capacity_bytes: 64,
        };
        let metrics = KvMetrics::new(&prometheus::Registry::new());
        let store = Store::new(config, Metrics::new(Some(&metrics), "serve")).unwrap();
        let ready = metrics.disk_state.with_label_values(&["serve", "ready"]);
        until(|| ready.get() == 1.0).await;
        Self { store, metrics }
    }

    fn count(&self, event: &str) -> u64 {
        self.metrics
            .disk_events
            .with_label_values(&["serve", event])
            .get()
    }

    async fn put(&self, row: &Arc<Row>) {
        let target = self.count("inserts") + 1;
        self.store.admit(&NS, row);
        until(|| self.count("inserts") == target).await;
    }

    fn load(&self, row: &Row) -> Option<Load> {
        self.store
            .load(&NS, &row.key, &Stats::default())
            .ok()
            .flatten()
    }

    async fn get(&self, row: &Row) -> Option<Arc<Row>> {
        receive(self.load(row)?).await
    }

    async fn stall(&self, row: &Row) -> (Load, tokio::sync::oneshot::Sender<()>) {
        let (release, waiting) = self.store.storage.pause();
        let load = self.load(row).unwrap();
        timeout(WAIT, waiting).await.unwrap().unwrap();
        (load, release)
    }
}

#[cfg(target_os = "linux")]
#[test]
fn file_size_limit_disables_cache_without_a_signal() {
    use rustix::process::{Resource, getrlimit, setrlimit};

    // The file-size limit is process-wide, and SIGXFSZ can kill the test runner.
    const CHILD: &str = "KVSTORE_TEST_FILE_LIMIT";
    if std::env::var_os(CHILD).is_none() {
        // Inherited log files may already exceed the child's soft limit.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("file_size_limit_disables_cache_without_a_signal")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let original = getrlimit(Resource::Fsize);
    let mut limit = original;
    limit.current = Some(4096);
    setrlimit(Resource::Fsize, limit).unwrap();
    let at_limit = open(dir.path(), 4096);
    let above_limit = open(dir.path(), 8192);
    setrlimit(Resource::Fsize, original).unwrap();
    at_limit.unwrap();
    let error = above_limit.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    // With SIGXFSZ ignored, the kernel also reports FileTooLarge (EFBIG).
    assert_eq!(error.raw_os_error(), None);
}

#[tokio::test]
async fn dropping_a_cache_releases_its_reported_resources() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), 128).await;
    f.put(&row(1, 1)).await;
    let state = f.metrics.disk_state.clone();
    let gauge = |name: &str| state.with_label_values(&["serve", name]).get();
    assert_eq!(gauge("occupied_slots"), 1.0);
    drop(f);
    let resources = [
        "ready",
        "capacity_bytes",
        "slots",
        "directory_bytes",
        "logical_bytes",
        "occupied_slots",
    ];
    until(|| resources.iter().all(|name| gauge(name) == 0.0)).await;
}

#[tokio::test]
async fn seeded_trace_returns_only_exact_immutable_rows_across_wraps() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), 1024).await;
    let mut rng = StdRng::seed_from_u64(42);
    let rows: Vec<_> = (0..32).map(|id| row(id, rng.gen_range(0..180))).collect();
    for step in 0..256 {
        let next = if step % 3 == 0 {
            0
        } else {
            rng.gen_range(0..rows.len())
        };
        f.put(&rows[next]).await;
        assert_exact(&f.get(&rows[next]).await.unwrap(), &rows[next]);
        for index in [0, rng.gen_range(0..rows.len())] {
            if let Some(hit) = f.get(&rows[index]).await {
                assert_exact(&hit, &rows[index]);
            }
        }
    }
}

#[tokio::test]
async fn stalled_read_cannot_join_or_publish_across_offset_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), 64).await;
    let original = row(1, 1);
    f.put(&original).await;
    let (old, release) = f.stall(&original).await;
    f.put(&row(2, 1)).await;
    f.put(&original).await;
    let (replacement, resume) = f.stall(&original).await;
    drop(release);
    assert!(receive(old).await.is_none());
    let joined = f.load(&original).unwrap();
    drop(resume);
    // Even a late subscriber can be the first one to consume the result.
    let (hit, promote) = timeout(WAIT, joined.receive()).await.unwrap().unwrap();
    assert!(promote);
    assert_exact(&hit, &original);
    let (other, promote) = timeout(WAIT, replacement.receive()).await.unwrap().unwrap();
    assert!(!promote);
    assert!(Arc::ptr_eq(&hit, &other));
    assert_eq!(f.count("reads"), 2);
}

#[tokio::test]
async fn cancelled_read_stays_charged_and_only_exact_subscribers_share_it() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), 128).await;
    let storage = &f.store.storage;
    // One directory set and 257 distinct keys guarantee a fingerprint collision.
    let mut seen = HashMap::new();
    let (original, alias) = (0..=256)
        .find_map(|id| {
            let candidate = row(id, 1);
            let hash = storage.hash.hash_one((&NS, &candidate.key));
            seen.insert(hash as u8, id)
                .map(|other| (row(other, 1), candidate))
        })
        .unwrap();
    f.put(&original).await;
    storage.flights.lock().bytes = READ_BYTES;
    assert!(f.store.load(&NS, &original.key, &Stats::default()).is_err());
    storage.flights.lock().bytes = 0;

    let (cancelled, release) = f.stall(&original).await;
    drop(cancelled);
    assert_eq!(storage.flights.lock().bytes, record_len(&NS, &original));
    assert!(f.load(&alias).is_none());
    let subscriber = f.load(&original).unwrap();
    drop(release);
    let hit = receive(subscriber).await.unwrap();
    assert_exact(&hit, &original);
    assert_eq!(f.count("reads"), 1);
    assert_eq!(storage.flights.lock().bytes, 0);
    assert_eq!(
        f.metrics
            .disk_state
            .with_label_values(&["serve", "read_bytes"])
            .get(),
        0.0
    );
    assert!(receive(f.load(&alias).unwrap()).await.is_none());
    assert_exact(&f.get(&original).await.unwrap(), &original);
}

#[tokio::test]
async fn cancelled_reads_still_count_toward_the_concurrency_limit() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), 64).await;
    let original = row(1, 1);
    let mut gates = Vec::new();
    for _ in 0..READS {
        // Each wrap creates a distinct flight, even for the same identity.
        f.put(&original).await;
        let (load, release) = f.stall(&original).await;
        drop(load);
        gates.push(release);
    }
    f.put(&original).await;
    assert!(f.store.load(&NS, &original.key, &Stats::default()).is_err());
    let flights = &f.store.storage.flights;
    assert_eq!(flights.lock().bytes, READS * 64);
    drop(gates);
    until(|| flights.lock().bytes == 0).await;
    assert_exact(&f.get(&original).await.unwrap(), &original);
}

#[tokio::test]
async fn stalled_io_does_not_hold_the_callers_runtime_open() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), 64).await;
    let original = row(1, 1);
    f.put(&original).await;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (release, waiting) = f.store.storage.pause();
    let load = {
        let _enter = runtime.enter();
        f.load(&original).unwrap()
    };
    let arrived = timeout(WAIT, waiting).await;
    let shutdown = tokio::task::spawn_blocking(move || drop(runtime));
    arrived.unwrap().unwrap();
    drop(load);
    let stopped = timeout(WAIT, shutdown).await;
    drop(release);
    stopped.expect("request runtime blocked on disk").unwrap();
}

#[tokio::test]
async fn corrupt_and_short_reads_miss_and_restart_is_cold() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), 64).await;
    let original = row(1, 1);
    f.put(&original).await;
    let file = &f.store.storage.device.get().unwrap().file;
    file.write_all_at(b"bad", 0).unwrap();
    assert!(f.get(&original).await.is_none());
    assert_eq!(f.count("rejected"), 1);
    file.set_len(20).unwrap();
    assert!(f.get(&original).await.is_none());
    assert_eq!(f.count("read_errors"), 1);
    f.put(&original).await;
    assert_exact(&f.get(&original).await.unwrap(), &original);
    drop(f);

    let restarted = Fixture::new(dir.path(), 64).await;
    assert!(restarted.load(&original).is_none());
    restarted.put(&original).await;
    assert_exact(&restarted.get(&original).await.unwrap(), &original);
}

#[tokio::test]
async fn failed_partial_overwrite_retires_old_bytes_without_publishing() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), 64).await;
    let old = row(1, 1);
    let new = row(2, 1);
    f.put(&old).await;
    let storage = &f.store.storage;
    let hash = storage.hash.hash_one((&NS, &new.key));
    let device = storage.device.get().unwrap();
    let locator = device.directory.lock().reserve(hash, 64).unwrap();
    let mut buffer = Vec::new();
    record::encode(&mut buffer, &storage.checksum, locator, &NS, &new);
    // Write a real prefix, then force a positional write error with a read-only descriptor.
    device.file.write_all_at(&buffer[..32], 0).unwrap();
    storage.flush(
        &File::open(dir.path()).unwrap(),
        &buffer,
        &[(hash, locator)],
    );
    assert_eq!(f.count("write_errors"), 1);
    assert!(f.load(&old).is_none());
    assert!(f.load(&new).is_none());
    f.put(&new).await;
    assert_exact(&f.get(&new).await.unwrap(), &new);
}

#[tokio::test]
async fn saturated_writer_drops_without_leaking_charges_then_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(dir.path(), (WRITE_QUEUE as u64 + 2) * 64).await;
    let original = row(1, 1);
    let budget = &f.store.write_bytes;
    let all = budget.try_acquire_many(WRITE_BYTES as u32).unwrap();
    f.store.admit(&NS, &original);
    assert_eq!(f.count("write_drops"), 1);
    drop(all);

    let accepted = {
        // The writer can dequeue one item but cannot reserve its file space.
        let _guard = f.store.storage.device.get().unwrap().directory.lock();
        for _ in 0..WRITE_QUEUE + 2 {
            f.store.admit(&NS, &original);
        }
        let dropped = f.count("write_drops") as usize - 1;
        assert!((1..=2).contains(&dropped));
        let accepted = WRITE_QUEUE + 2 - dropped;
        let charge = original.weight() + NS.len();
        assert_eq!(WRITE_BYTES - budget.available_permits(), accepted * charge);
        accepted
    };
    until(|| f.count("inserts") == accepted as u64).await;
    assert_eq!(budget.available_permits(), WRITE_BYTES);
    let next = row(2, 1);
    f.put(&next).await;
    assert_exact(&f.get(&next).await.unwrap(), &next);
}
