// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Run with `cargo test --release -p sui-kvstore --lib cache_contention -- --ignored --nocapture`.
//! Seed complete ranges over gRPC, then isolate cache costs from transport and server scheduling.
//! Override the shard count with CACHE_BENCH_SHARDS and the sample duration with CACHE_BENCH_MS.
//! For end-to-end overlap latency, replace `cache_contention` with `point_overlap_latency`.

mod bitmap;

use std::ops::Bound::Included;
use std::sync::{Arc, Barrier, LazyLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::StreamExt;
use futures::TryStreamExt;
use itertools::Itertools;
use prometheus::Registry;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use sui_types::base_types::{ObjectID, SequenceNumber};
use sui_types::storage::ObjectKey;

use super::super::{BigTableClient, KvMetrics, Read};
use crate::bigtable::mock_server::MockBigtableServer;
use crate::tables::objects_v2::{NAME, encode_key};

const OBJECTS: usize = 512;
const VERSIONS: usize = 8;

#[derive(Clone, Copy, Debug)]
enum Load {
    Spread,
    Hot,
    Batch,
    Scan,
    Mixed,
}

async fn read(client: &mut BigTableClient, keys: &[Vec<u8>], load: Load, index: usize) {
    let base = (index % OBJECTS) * VERSIONS;
    let (request, kind, count) = match load {
        Load::Scan => (
            client.range_scan_request(
                NAME,
                Included(Bytes::copy_from_slice(&keys[base])),
                Included(Bytes::copy_from_slice(&keys[base + VERSIONS - 1])),
                VERSIONS as i64,
                false,
                None,
            ),
            Read::Scan(Some(1)),
            VERSIONS,
        ),
        Load::Batch => {
            let batch = (0..VERSIONS)
                .map(|i| keys[(base + i * VERSIONS) % keys.len()].clone())
                .collect();
            (
                client.build_multi_get_request(NAME, batch, None),
                Read::Points,
                VERSIONS,
            )
        }
        Load::Hot | Load::Spread => {
            let key = if matches!(load, Load::Hot) { 0 } else { base };
            (
                client.build_multi_get_request(NAME, vec![keys[key].clone()], None),
                Read::Points,
                1,
            )
        }
        Load::Mixed => unreachable!(),
    };
    let rows = client.typed_read(NAME, request, kind).await.unwrap();
    let actual = rows
        .try_fold(0, |n, (_, cells, _)| async move {
            assert_eq!(cells[0].1.len(), 256);
            Ok(n + 1)
        })
        .await
        .unwrap();
    assert_eq!(actual, count);
}

fn bench_cache(bytes: usize) -> Arc<super::Cache> {
    let shards = std::env::var("CACHE_BENCH_SHARDS").map_or(256, |s| s.parse().unwrap());
    assert!(shards > 0, "CACHE_BENCH_SHARDS must be positive");
    Arc::new(super::Cache::sharded(bytes, shards))
}

// Unlike the warm measurements, these include loopback gRPC and the mock's own locks.
async fn cold_reads(client: &mut BigTableClient, keys: &[Vec<u8>], mock: &MockBigtableServer) {
    const WORKERS: usize = 16;
    const WIDTH: usize = 16;
    // The payloads alone fill the budget, but each shard must fit a row
    // and its index even at 256 shards.
    client.cache = Some(bench_cache(1 << 20));
    let barrier = Arc::new(tokio::sync::Barrier::new(WORKERS));
    let start = Arc::new(LazyLock::new(Instant::now));
    let mut tasks = tokio::task::JoinSet::new();
    for chunk in keys.chunks_exact(keys.len() / WORKERS) {
        let batches = chunk.to_vec();
        let mut client = client.clone();
        let barrier = barrier.clone();
        let start = start.clone();
        tasks.spawn(async move {
            barrier.wait().await;
            LazyLock::force(&start);
            for keys in batches.as_chunks::<WIDTH>().0 {
                let rows = client.multi_get(NAME, keys.to_vec(), None).await.unwrap();
                assert_eq!(rows.len(), WIDTH);
            }
        });
    }
    tasks.join_all().await;
    let elapsed = start.elapsed();
    let calls = mock.read_rows_requests().await.len();
    assert_eq!(calls, keys.len() / WIDTH);
    let events = &client.metrics.as_ref().unwrap().cache_events;
    let count = |event| {
        events
            .with_label_values(&[NAME, "batch", "sealed", event])
            .get()
    };
    let evictions = count("eviction");
    assert_eq!(count("oversized"), 0, "churn rows must fit a shard");
    assert!(evictions > 0, "churn must evict cached rows");
    println!(
        "Churn workers={WORKERS} batches/s={:.0} wires={calls} evictions={evictions}",
        calls as f64 / elapsed.as_secs_f64()
    );
    mock.clear_read_rows_calls().await;

    client.cache = Some(bench_cache(256 << 20));
    overlapping_reads(client, keys, mock, WORKERS).await;
    for lazy in [false, true] {
        fanout(client, keys, mock, lazy).await;
    }
}

// Order the opens so one worker cannot overtake another during registration.
// All reads stay in flight until the last worker has assembled its request.
async fn overlapping_reads(
    client: &BigTableClient,
    keys: &[Vec<u8>],
    mock: &MockBigtableServer,
    workers: usize,
) {
    let mut gates = Vec::with_capacity(workers);
    let mut expected = Vec::with_capacity(workers);
    let mut tasks = tokio::task::JoinSet::new();
    for worker in 0..workers {
        let tail = (worker + 1) * VERSIONS;
        let batch: Vec<_> = keys[..VERSIONS]
            .iter()
            .chain(&keys[tail..tail + VERSIONS])
            .cloned()
            .collect();
        // Each previous wire contributes one joinable leader until the
        // shared prefix is exhausted. The private tail is always a miss.
        let misses = batch[worker.min(VERSIONS)..].to_vec();
        expected.push(client.build_multi_get_request(NAME, misses, None));
        let gate = mock.pause_next_read_rows(None).await;
        let client = client.clone();
        tasks.spawn(async move {
            checked_multi_get(&client, &batch).await;
        });
        gate.wait_for_arrival().await;
        gates.push(gate);
    }
    for gate in gates {
        gate.release();
    }
    tasks.join_all().await;
    let requests = mock.read_rows_requests().await;
    assert_eq!(requests, expected);
    let physical_keys: usize = requests
        .iter()
        .map(|r| r.rows.as_ref().unwrap().row_keys.len())
        .sum();
    println!(
        "Overlap workers={workers} logical_keys={} physical_keys={physical_keys}",
        workers * VERSIONS * 2
    );
    mock.clear_read_rows_calls().await;
}

async fn fanout(
    client: &mut BigTableClient,
    keys: &[Vec<u8>],
    mock: &MockBigtableServer,
    lazy: bool,
) {
    const WORKERS: usize = 16;
    client.cache = Some(bench_cache(256 << 20));
    const GROUPS: usize = 32;
    let mut delivery = Duration::ZERO;
    for keys in keys.as_chunks::<VERSIONS>().0.iter().take(GROUPS) {
        let gate = mock.pause_next_read_rows(Some(0)).await;
        let request = client.range_scan_request(
            NAME,
            Included(keys[0].clone().into()),
            Included(keys[VERSIONS - 1].clone().into()),
            VERSIONS as i64,
            false,
            None,
        );
        let mut readers = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let rows = if lazy {
                client
                    .typed_read(NAME, request.clone(), Read::Scan(Some(1)))
                    .await
                    .unwrap()
                    .boxed()
            } else {
                client.cache.as_ref().unwrap().read(
                    client,
                    NAME,
                    request.clone(),
                    super::Policy::immutable(super::Projection::All),
                )
            };
            readers.push(rows);
        }
        // One lazy subscriber must overflow and recover from its own cursor.
        let paused = lazy.then(|| readers.pop().unwrap());
        gate.wait_for_arrival().await;
        let mut tasks = tokio::task::JoinSet::new();
        let start = Instant::now();
        gate.release();
        let consume = |rows: super::Rows| async move {
            rows.map_ok(|(key, _, _)| key)
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
        };
        for rows in readers {
            tasks.spawn(consume(rows));
        }
        for actual in tasks.join_all().await {
            assert_eq!(actual, keys[..]);
        }
        if let Some(rows) = paused {
            assert_eq!(consume(rows).await, keys[..]);
        }
        delivery += start.elapsed();
    }
    let calls = mock.read_rows_requests().await.len();
    if !lazy {
        assert_eq!(calls, GROUPS);
    }
    let mode = if lazy { "Lazy" } else { "Drained" };
    println!(
        "{mode}Fanout readers={WORKERS} rows/s={:.0} wires={calls}",
        (GROUPS * WORKERS * VERSIONS) as f64 / delivery.as_secs_f64()
    );
    mock.clear_read_rows_calls().await;
}

// Compare the same two-row request with and without overlap between processing
// a ready prefix and waiting for a cold suffix. Start counts include cancelled opens.
async fn prefix_demand(client: &mut BigTableClient, keys: &[Vec<u8>], mock: &MockBigtableServer) {
    const SAMPLES: usize = 16;
    let groups = &keys.as_chunks::<VERSIONS>().0[..SAMPLES];
    for needed in [1, 2] {
        for mode in ["uncached", "eager", "lazy"] {
            client.cache = (mode != "uncached").then(|| bench_cache(256 << 20));
            let mut policy = super::Policy::immutable(super::Projection::All);
            policy.partition = super::Partition::Prefix(ObjectID::LENGTH);
            if mode == "lazy" {
                policy.retention = Some(super::LAZY_RETENTION);
            }
            if client.cache.is_some() {
                let warm = groups.iter().map(|g| g[0].clone()).collect();
                assert_eq!(
                    client.multi_get(NAME, warm, None).await.unwrap().len(),
                    SAMPLES
                );
            }
            mock.set_read_rows_latency(Duration::from_millis(2)).await;
            let mut samples = Vec::new();
            for group in groups {
                let request = client.range_scan_request(
                    NAME,
                    Included(group[0].clone().into()),
                    Included(group[1].clone().into()),
                    2,
                    false,
                    None,
                );
                let start = Instant::now();
                let mut rows = match &client.cache {
                    Some(cache) => cache.read(client, NAME, request, policy.clone()),
                    None => client
                        .timestamped_read_rows_stream(request, NAME)
                        .await
                        .unwrap()
                        .boxed(),
                };
                assert_eq!(rows.try_next().await.unwrap().unwrap().0, group[0]);
                tokio::time::sleep(Duration::from_millis(1)).await;
                if needed == 2 {
                    assert_eq!(rows.try_next().await.unwrap().unwrap().0, group[1]);
                }
                samples.push(start.elapsed());
            }
            let starts = client
                .cache
                .as_ref()
                .map_or(SAMPLES, |cache| cache.started_scans());
            assert_eq!(
                starts,
                if mode == "lazy" && needed == 1 {
                    0
                } else {
                    SAMPLES
                }
            );
            samples.sort_unstable();
            println!(
                "Prefix mode={mode} needed={needed} starts={starts}/{SAMPLES} median_us={}",
                samples[SAMPLES / 2].as_micros()
            );
            mock.set_read_rows_latency(Duration::ZERO).await;
            mock.clear_read_rows_calls().await;
        }
    }
}

async fn seed(
    objects: usize,
) -> (
    BigTableClient,
    Vec<Vec<u8>>,
    MockBigtableServer,
    tokio::task::JoinHandle<()>,
) {
    let mock = MockBigtableServer::new();
    let mut keys = Vec::new();
    for i in 0..objects {
        let mut id = [0; ObjectID::LENGTH];
        id[..8].copy_from_slice(&(i as u64).to_be_bytes());
        for version in (1..=VERSIONS).rev() {
            let key = encode_key(&ObjectKey(
                ObjectID::new(id),
                SequenceNumber::from_u64(version as u64),
            ));
            mock.insert_row(
                NAME,
                Bytes::copy_from_slice(&key),
                [("v", Bytes::from_static(&[1; 256]))],
            )
            .await;
            keys.push(key);
        }
    }
    let (addr, server) = mock.start().await.unwrap();
    let mut client = BigTableClient::new_local(addr.to_string(), "bench".into())
        .await
        .unwrap()
        .with_point_read_bound(1)
        .with_cache_progress(|_| {
            Some(CommitterWatermark {
                epoch_hi_inclusive: 0,
                checkpoint_hi_inclusive: 1,
                tx_hi: 1,
                timestamp_ms_hi_inclusive: 1,
            })
        });
    client.metrics = Some(KvMetrics::new(&Registry::new()));
    (client, keys, mock, server)
}

async fn checked_multi_get(client: &BigTableClient, keys: &[Vec<u8>]) -> Duration {
    let mut client = client.clone();
    let request = keys.to_vec();
    let start = Instant::now();
    let rows = client.multi_get(NAME, request, None).await.unwrap();
    let elapsed = start.elapsed();
    let expected = [(Bytes::from_static(b"v"), Bytes::from_static(&[1; 256]))];
    for ((key, cells), wanted) in rows.iter().zip_eq(keys) {
        assert_eq!(key, wanted);
        assert_eq!(cells.as_slice(), expected);
    }
    elapsed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cold_batches_join_successive_leaders_then_hit_resident_rows() {
    const WORKERS: usize = VERSIONS + 2;
    let (client, keys, mock, server) = seed(WORKERS + 1).await;
    let client = client.with_read_cache(16 << 20);
    overlapping_reads(&client, &keys, &mock, WORKERS).await;
    checked_multi_get(&client, &keys).await;
    assert!(mock.read_rows_requests().await.is_empty());
    server.abort();
}

const BATCH_KEYS: usize = 1_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn last_point_finishes_while_the_batch_its_duplicate_and_its_leader_wait() {
    let (client, keys, mock, server) = seed(BATCH_KEYS.div_ceil(VERSIONS)).await;
    let client = client.with_read_cache(16 << 20);
    let batch = &keys[..BATCH_KEYS];
    let last = &batch[BATCH_KEYS - 1..];
    let gate = mock.pause_next_read_rows(None).await;
    tokio::join!(checked_multi_get(&client, batch), async {
        gate.wait_for_arrival().await;
        let mut identical = std::pin::pin!(checked_multi_get(&client, batch));
        let mut leading = std::pin::pin!(checked_multi_get(&client, &batch[..1]));
        assert!(futures::poll!(&mut identical).is_pending());
        assert!(futures::poll!(&mut leading).is_pending());
        tokio::time::timeout(Duration::from_secs(5), checked_multi_get(&client, last))
            .await
            .expect("last point waited for the stalled batch");
        assert!(futures::poll!(&mut identical).is_pending());
        assert!(futures::poll!(&mut leading).is_pending());
        gate.release();
        tokio::join!(identical, leading);
    });
    assert_eq!(
        mock.read_rows_requests().await,
        [
            client.build_multi_get_request(NAME, batch.to_vec(), None),
            client.build_multi_get_request(NAME, last.to_vec(), None),
        ]
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual point overlap latency benchmark"]
async fn point_overlap_latency() {
    const ROUNDS: usize = 100;
    const HOLD: Duration = Duration::from_millis(10);
    let end = BATCH_KEYS + BATCH_KEYS / 2;
    let (client, keys, mock, server) = seed(end.div_ceil(VERSIONS)).await;
    let batch = &keys[..BATCH_KEYS];
    let last = &batch[BATCH_KEYS - 1..];
    for (name, peer, fan_in) in [
        ("identical", batch, 1),
        ("half-overlap", &keys[BATCH_KEYS / 2..end], 1),
        ("leading", &batch[..1], 1),
        ("trailing", last, 1),
        ("trailing", last, 16),
    ] {
        let mut samples = Vec::with_capacity(ROUNDS * fan_in);
        let mut starts = 0;
        let mut physical_keys = 0;
        let mut bytes = 0;
        for _ in 0..ROUNDS {
            let client = client.clone().with_read_cache(16 << 20);
            let gate = mock.pause_next_read_rows(None).await;
            let (_, latencies) = tokio::join!(checked_multi_get(&client, batch), async {
                gate.wait_for_arrival().await;
                let peers = futures::future::join_all(
                    (0..fan_in).map(|_| checked_multi_get(&client, peer)),
                );
                // The first poll assembles every peer before the hold starts.
                let (latencies, ()) = tokio::join!(
                    biased;
                    peers,
                    async {
                        tokio::time::sleep(HOLD).await;
                        gate.release();
                    }
                );
                latencies
            });
            samples.extend(latencies);
            let requests = mock.read_rows_requests().await;
            starts += requests.len();
            physical_keys += requests
                .iter()
                .map(|r| r.rows.as_ref().unwrap().row_keys.len())
                .sum::<usize>();
            bytes += mock.read_rows_bytes().await;
            mock.clear_read_rows_calls().await;
        }
        samples.sort_unstable();
        let percentile = |p: usize| samples[(p * samples.len()).div_ceil(100) - 1].as_micros();
        println!(
            "PointOverlap peer={name} fan_in={fan_in} rounds={ROUNDS} hold_ms={} n={} \
             p50_us={} p99_us={} starts={starts} physical_keys={physical_keys} response_bytes={bytes}",
            HOLD.as_millis(),
            samples.len(),
            percentile(50),
            percentile(99)
        );
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "manual threaded cache benchmark"]
async fn cache_contention() {
    let (mut client, keys, mock, server) = seed(OBJECTS).await;
    cold_reads(&mut client, &keys, &mock).await;
    prefix_demand(&mut client, &keys, &mock).await;
    client.cache = Some(bench_cache(256 << 20));
    // RandomState varies between runs. Report how widely the working set and
    // the eight-key batches spread rather than assuming uniform routing.
    let cache = client.cache.as_ref().unwrap();
    let mut policy = super::Policy::immutable(super::Projection::All);
    policy.partition = super::Partition::Prefix(ObjectID::LENGTH);
    let scope = super::Scope {
        table: NAME.into(),
        retry: client.read_rows_retry,
        policy,
        stats: Default::default(),
    };
    let mut occupancy = vec![0; cache.shards.len()];
    let shards: Vec<_> = keys
        .iter()
        .step_by(VERSIONS)
        .map(|key| {
            let shard = cache.shard_index(&scope, key);
            occupancy[shard] += 1;
            shard
        })
        .collect();
    let distinct: usize = (0..OBJECTS)
        .map(|i| {
            let mut batch = std::array::from_fn::<_, VERSIONS, _>(|j| shards[(i + j) % OBJECTS]);
            batch.sort_unstable();
            1 + batch.windows(2).filter(|w| w[0] != w[1]).count()
        })
        .sum();
    println!(
        "shards={} occupied={} max_objects={} mean_shards_per_batch={:.2}",
        occupancy.len(),
        occupancy.iter().filter(|&&n| n != 0).count(),
        occupancy.iter().max().unwrap(),
        distinct as f64 / OBJECTS as f64
    );
    for i in 0..OBJECTS {
        read(&mut client, &keys, Load::Scan, i).await;
    }
    mock.clear_read_rows_calls().await;
    let duration =
        Duration::from_millis(std::env::var("CACHE_BENCH_MS").map_or(250, |s| s.parse().unwrap()));
    assert!(!duration.is_zero(), "CACHE_BENCH_MS must be positive");
    for load in [
        Load::Spread,
        Load::Hot,
        Load::Batch,
        Load::Scan,
        Load::Mixed,
    ] {
        for threads in [1, 4, 16, 32, 64, 256] {
            let barrier = Arc::new(Barrier::new(threads));
            let start = LazyLock::new(Instant::now);
            let mut samples = Vec::new();
            let mut elapsed = Duration::ZERO;
            std::thread::scope(|scope| {
                let workers: Vec<_> = (0..threads)
                    .map(|worker| {
                        let barrier = barrier.clone();
                        let start = &start;
                        let mut client = client.clone();
                        let keys = &keys;
                        let runtime = tokio::runtime::Handle::current();
                        scope.spawn(move || {
                            runtime.block_on(async move {
                                let mut times = Vec::new();
                                let mut index = worker * 101;
                                barrier.wait();
                                let start = **start;
                                while start.elapsed() < duration {
                                    index = index.wrapping_mul(1664525).wrapping_add(1013904223);
                                    let kind = match load {
                                        Load::Mixed => match (index >> 16) % 10 {
                                            0 => Load::Scan,
                                            1 => Load::Batch,
                                            2..=4 => Load::Hot,
                                            _ => Load::Spread,
                                        },
                                        other => other,
                                    };
                                    let before = Instant::now();
                                    read(&mut client, keys, kind, index >> 24).await;
                                    times.push(before.elapsed().as_nanos() as u64);
                                }
                                (times, start.elapsed())
                            })
                        })
                    })
                    .collect();
                for worker in workers {
                    let (times, time) = worker.join().unwrap();
                    elapsed = elapsed.max(time);
                    samples.extend(times);
                }
            });
            assert!(
                !samples.is_empty(),
                "increase CACHE_BENCH_MS to collect samples"
            );
            samples.sort_unstable();
            println!(
                "{load:?} threads={threads} req/s={:.0} p50_ns={} p99_ns={} n={}",
                samples.len() as f64 / elapsed.as_secs_f64(),
                samples[samples.len() / 2],
                samples[samples.len() * 99 / 100],
                samples.len()
            );
            assert!(mock.read_rows_requests().await.is_empty());
        }
    }
    server.abort();
}
