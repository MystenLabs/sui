// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::TryStreamExt;
use prometheus::Registry;
use prost::Message;
use tempfile::TempDir;
use tokio::time::timeout;

use super::super::{BigTableClient, KvMetrics, Policy, Projection, Rows};
use crate::bigtable::mock_server::MockBigtableServer;
use crate::{DiskCacheConfig, DiskCacheMode};

const TABLE: &str = "rows";

struct Reader {
    client: BigTableClient,
    mock: MockBigtableServer,
    server: tokio::task::JoinHandle<()>,
    _dir: TempDir,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Reader {
    async fn new(mode: Option<DiskCacheMode>, missing: bool, ram: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mock = MockBigtableServer::new();
        let (addr, server) = mock.start().await.unwrap();
        let mut client = BigTableClient::new_local(addr.to_string(), "test".into())
            .await
            .unwrap();
        client.metrics = Some(KvMetrics::new(&Registry::new()));
        client = client.with_read_cache(ram);
        if let Some(mode) = mode {
            let path = matches!(mode, DiskCacheMode::Serve).then(|| {
                if missing {
                    dir.path().join("missing")
                } else {
                    dir.path().to_owned()
                }
            });
            client = client
                .with_disk_cache(DiskCacheConfig {
                    mode,
                    path,
                    capacity_bytes: 4 << 20,
                    index_capacity_bytes: 64 << 10,
                })
                .unwrap();
        }
        let reader = Self {
            client,
            mock,
            server,
            _dir: dir,
        };
        if matches!(mode, Some(DiskCacheMode::Serve)) {
            reader
                .wait(|| {
                    if missing {
                        reader.event("open_errors") == 1
                    } else {
                        reader
                            .client
                            .metrics
                            .as_ref()
                            .unwrap()
                            .disk_state
                            .with_label_values(&["serve", "ready"])
                            .get()
                            == 1.
                    }
                })
                .await;
        }
        reader
    }

    fn event(&self, event: &str) -> u64 {
        self.client
            .metrics
            .as_ref()
            .unwrap()
            .disk_events
            .with_label_values(&["serve", event])
            .get()
    }

    async fn wait(&self, ready: impl Fn() -> bool) {
        timeout(Duration::from_secs(5), async {
            while !ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    fn open(&self, keys: Vec<Vec<u8>>) -> Rows {
        let request = self.client.build_multi_get_request(TABLE, keys, None);
        self.client.cache.as_ref().unwrap().read(
            &self.client,
            TABLE,
            request,
            Policy::immutable(Projection::All),
        )
    }
}

#[tokio::test]
async fn missing_device_keeps_bigtable_available() {
    let reader = Reader::new(Some(DiskCacheMode::Serve), true, 1).await;
    reader
        .mock
        .insert_row(TABLE, vec![1], [("v", "value".into())])
        .await;
    for _ in 0..2 {
        assert_eq!(
            reader
                .open(vec![vec![1]])
                .try_next()
                .await
                .unwrap()
                .unwrap()
                .1[0]
                .1,
            "value"
        );
    }
    assert_eq!(reader.mock.read_rows_requests().await.len(), 2);
    assert_eq!(reader.event("write_drops"), 2);
}

#[tokio::test]
async fn promotion_uses_the_same_resident_budget_and_preserves_a_ready_prefix() {
    let mut reader = Reader::new(Some(DiskCacheMode::Serve), false, 16 << 10).await;
    std::sync::Arc::get_mut(reader.client.cache.as_mut().unwrap())
        .unwrap()
        .set_disk_read_timeout(Duration::from_secs(5));
    for key in [1, 2] {
        reader
            .mock
            .insert_row(TABLE, vec![key], [("v", Bytes::from(vec![key; 9000]))])
            .await;
    }
    for key in [2, 1] {
        assert_eq!(
            reader
                .open(vec![vec![key]])
                .try_next()
                .await
                .unwrap()
                .unwrap()
                .0,
            &[key][..]
        );
    }
    reader.wait(|| reader.event("inserts") == 2).await;
    let (release, waiting) = reader.client.cache.as_ref().unwrap().gate_disk_read();
    let mut rows = reader.open(vec![vec![1], vec![2]]);
    timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    let prefix = futures::FutureExt::now_or_never(rows.try_next());
    drop(release);
    assert_eq!(prefix.unwrap().unwrap().unwrap().0, &[1u8][..]);
    assert_eq!(rows.try_next().await.unwrap().unwrap().0, &[2u8][..]);
    assert_eq!(
        reader
            .open(vec![vec![2]])
            .try_next()
            .await
            .unwrap()
            .unwrap()
            .0,
        &[2u8][..]
    );
    assert_eq!(reader.event("reads"), 1);
    assert_eq!(reader.mock.read_rows_requests().await.len(), 2);
}

#[tokio::test]
async fn a_hundred_resident_keys_can_eliminate_one_wire_with_32_read_slots() {
    let mut reader = Reader::new(Some(DiskCacheMode::Serve), false, 1).await;
    std::sync::Arc::get_mut(reader.client.cache.as_mut().unwrap())
        .unwrap()
        .set_disk_read_timeout(Duration::from_secs(5));
    let keys: Vec<_> = (0..100u8).map(|key| vec![key]).collect();
    for key in &keys {
        reader
            .mock
            .insert_row(TABLE, key.clone(), [("v", Bytes::copy_from_slice(key))])
            .await;
    }
    let cold = reader
        .open(keys.clone())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(cold.len(), 100);
    reader.wait(|| reader.event("inserts") == 100).await;
    let warm = reader.open(keys).try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(warm, cold);
    assert_eq!(reader.mock.read_rows_requests().await.len(), 1);
    assert_eq!(reader.event("read_drops"), 0);
    assert_eq!(reader.event("hit_keys"), 100);
}

#[tokio::test]
async fn residual_splits_respect_both_wire_limits() {
    for (count, size) in [(10_002u32, 4), (8_300, 61)] {
        let mut reader = Reader::new(Some(DiskCacheMode::Serve), false, 1).await;
        std::sync::Arc::get_mut(reader.client.cache.as_mut().unwrap())
            .unwrap()
            .set_disk_read_timeout(Duration::from_secs(5));
        let keys: Vec<_> = (0..count)
            .map(|i| {
                let mut key = vec![0; size];
                key[..4].copy_from_slice(&i.to_be_bytes());
                key
            })
            .collect();
        reader
            .mock
            .insert_row(TABLE, keys[0].clone(), [("v", "first".into())])
            .await;
        let first = reader
            .open(vec![keys[0].clone()])
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        reader.wait(|| reader.event("inserts") == 1).await;
        reader.mock.clear_read_rows_calls().await;
        assert_eq!(
            reader
                .open(keys.clone())
                .try_collect::<Vec<_>>()
                .await
                .unwrap(),
            first
        );
        let requests = reader.mock.read_rows_requests().await;
        assert_eq!(requests.len(), 2);
        for request in &requests {
            let count = request.rows.as_ref().unwrap().row_keys.len();
            assert!((1..=10_000).contains(&count));
            assert_eq!(request.rows_limit, count as i64);
            assert!(request.encoded_len() <= 512 * 1024);
        }
        assert!(
            requests
                .into_iter()
                .flat_map(|r| r.rows.unwrap().row_keys)
                .eq(keys.into_iter().skip(1))
        );
    }
}

#[tokio::test]
#[ignore = "Loopback mock and page cache; not a device benchmark"]
async fn disk_overhead() {
    for (name, mode, missing, ram, width) in [
        ("RAM-only", None, false, 1, 4),
        ("shadow", Some(DiskCacheMode::Shadow), false, 1, 4),
        ("disk", Some(DiskCacheMode::Serve), false, 1, 4),
        ("partial", Some(DiskCacheMode::Serve), false, 1, 5),
        ("unavailable", Some(DiskCacheMode::Serve), true, 1, 4),
        ("L1", None, false, 1 << 20, 4),
        ("L1+disk", Some(DiskCacheMode::Serve), false, 1 << 20, 4),
    ] {
        let reader = Reader::new(mode, missing, ram).await;
        for key in 0..4 {
            reader
                .mock
                .insert_row(TABLE, vec![key], [("v", Bytes::from(vec![key; 2000]))])
                .await;
        }
        let mut first = Vec::new();
        let mut total = Vec::new();
        for i in 0..=200 {
            let keys = (0..width).map(|key| vec![key]).collect();
            let start = Instant::now();
            let mut rows = reader.open(keys);
            assert_eq!(rows.try_next().await.unwrap().unwrap().0, &[0u8][..]);
            let head = start.elapsed();
            assert_eq!(rows.try_collect::<Vec<_>>().await.unwrap().len(), 3);
            let elapsed = start.elapsed();
            if i == 0 {
                if matches!(mode, Some(DiskCacheMode::Serve)) && !missing {
                    reader.wait(|| reader.event("inserts") == 4).await;
                }
                reader.mock.clear_read_rows_calls().await;
                continue;
            }
            first.push(head);
            total.push(elapsed);
        }
        first.sort_unstable();
        total.sort_unstable();
        let calls = reader.mock.read_rows_requests().await;
        let seeks = calls
            .iter()
            .map(|r| r.rows.as_ref().unwrap().row_keys.len())
            .sum::<usize>();
        println!(
            "{name}: first p50/p99 {:?}/{:?}, total {:?}/{:?}, calls={} seeks={seeks} disk reads={} hits={} timeouts={} writes={} bytes",
            first[99],
            first[197],
            total[99],
            total[197],
            calls.len(),
            reader.event("reads"),
            reader.event("hit_keys"),
            reader.event("timeouts"),
            reader.event("written_bytes")
        );
    }
}
