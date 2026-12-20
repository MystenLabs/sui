// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Run with `cargo test --release -p sui-kvstore --lib bitmap_shard_contention -- --ignored --nocapture`.
//! CACHE_BENCH_MS sets the target measured time per case, excluding warmup and eviction.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Barrier, LazyLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::TryStreamExt;
use prometheus::Registry;
use roaring::RoaringBitmap;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use sui_inverted_index::{BitmapBucketSource, IndexDimension, ScanDirection, encode_dimension_key};
use tokio::runtime::Handle;

use super::super::{Cache, timing};
use super::{BigTableClient, KvMetrics, MockBigtableServer};
use crate::bigtable::client::bitmap_query::{BigTableBitmapSource, BitmapIndexSpec};
use crate::tables::{BitmapSchema, transaction_bitmap_index};

const TX: BitmapIndexSpec = BitmapIndexSpec::tx(BitmapSchema::V2);
const BUCKETS: u64 = 4_000;
const TIP: u64 = BUCKETS * TX.bucket_size;
const END: u64 = TIP + 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    TipOnly,
    Cached,
    Fragmented,
}

fn dimension() -> Vec<u8> {
    encode_dimension_key(IndexDimension::Sender, &[0x11; 32])
}

async fn scan(source: &BigTableBitmapSource, range: Range<u64>) {
    let mut expected = range.start / TX.bucket_size;
    let end = range.end.div_ceil(TX.bucket_size);
    let mut stream = source.scan_bucket_stream(dimension(), range, ScanDirection::Ascending);
    while let Some((bucket, bitmap)) = stream.try_next().await.unwrap() {
        assert_eq!(bucket, expected);
        assert!(bitmap.contains(1));
        expected += 1;
    }
    assert_eq!(expected, end);
}

// Merge exact nanosecond frequencies between windows rather than retaining every
// acquisition for the entire run. Nothing updates the maps on the measured path.
#[derive(Default)]
struct Distribution {
    counts: BTreeMap<u64, usize>,
    n: usize,
}

impl Distribution {
    fn record(&mut self, ns: u64) {
        *self.counts.entry(ns).or_default() += 1;
        self.n += 1;
    }

    fn percentile(&self, p: usize) -> u64 {
        let mut rank = (self.n * p).div_ceil(100);
        for (&ns, &count) in &self.counts {
            if rank <= count {
                return ns;
            }
            rank -= count;
        }
        panic!("no samples")
    }
}

#[derive(Default)]
struct Samples {
    response: Distribution,
    wait: Distribution,
    hold: Distribution,
    planning: Distribution,
}

impl Samples {
    fn merge(&mut self, times: Vec<u64>, locks: Vec<(u64, u64)>) {
        for time in times {
            self.response.record(time);
        }
        for (wait, hold) in locks {
            self.wait.record(wait);
            self.hold.record(hold);
        }
    }

    fn report(&self, role: &str, elapsed: Duration) {
        println!(
            "  role={role} scans={} scans/s={:.0} response_p99_ns={} locks={} \
             wait_p50_ns={} wait_p99_ns={} wait_max_ns={} \
             hold_p50_ns={} hold_p99_ns={} hold_max_ns={}",
            self.response.n,
            self.response.n as f64 / elapsed.as_secs_f64(),
            self.response.percentile(99),
            self.wait.n,
            self.wait.percentile(50),
            self.wait.percentile(99),
            self.wait.percentile(100),
            self.hold.percentile(50),
            self.hold.percentile(99),
            self.hold.percentile(100),
        );
        if self.planning.n != 0 {
            println!(
                "  first_lock_hold_p50_ns={} first_lock_hold_p99_ns={}",
                self.planning.percentile(50),
                self.planning.percentile(99)
            );
        }
    }
}

// The history worker drives the window. Each fragmented window ends after one
// scan so all tip workers can drain before the next eviction takes the shard.
fn window(
    runtime: &Handle,
    source: &BigTableBitmapSource,
    load: Load,
    workers: usize,
    duration: Duration,
    tip: &mut Samples,
    history: &mut Samples,
) -> Duration {
    let barrier = Barrier::new(workers + 1);
    let start = LazyLock::new(Instant::now);
    std::thread::scope(|scope| {
        // Dropping the marker also releases workers if the history scan panics.
        let running = Arc::new(());
        let tips: Vec<_> = (0..workers)
            .map(|_| {
                let running = Arc::downgrade(&running);
                let barrier = &barrier;
                let start = &start;
                scope.spawn(move || {
                    runtime.block_on(async {
                        let mut times = Vec::new();
                        timing::start();
                        barrier.wait();
                        let start = **start;
                        while times.len() < 2 || running.strong_count() != 0 {
                            let before = Instant::now();
                            scan(source, TIP..END).await;
                            times.push(before.elapsed().as_nanos() as u64);
                        }
                        (start.elapsed(), times, timing::finish())
                    })
                })
            })
            .collect();
        let mut times = Vec::new();
        let mut starts = Vec::new();
        timing::start();
        barrier.wait();
        let start = *start;
        if load == Load::TipOnly {
            std::thread::sleep(duration);
        } else {
            runtime.block_on(async {
                loop {
                    // Measure planning separately from registration closure
                    // and the per-row publications of fragmented scans.
                    starts.push(timing::sample_count());
                    let before = Instant::now();
                    scan(source, 0..TIP).await;
                    times.push(before.elapsed().as_nanos() as u64);
                    if load == Load::Fragmented || start.elapsed() >= duration {
                        break;
                    }
                }
            });
        }
        drop(running);
        let mut elapsed = start.elapsed();
        let locks = timing::finish();
        for start in starts {
            history.planning.record(locks[start].1);
        }
        history.merge(times, locks);
        for worker in tips {
            let (time, times, locks) = worker.join().unwrap();
            elapsed = elapsed.max(time);
            tip.merge(times, locks);
        }
        elapsed
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual threaded bitmap shard benchmark"]
async fn bitmap_shard_contention() {
    let duration =
        Duration::from_millis(std::env::var("CACHE_BENCH_MS").map_or(250, |s| s.parse().unwrap()));
    assert!(!duration.is_zero(), "CACHE_BENCH_MS must be positive");
    let mock = MockBigtableServer::new();
    let dimension = dimension();
    let mut bytes = Vec::new();
    RoaringBitmap::from_iter([1, 5, 9])
        .serialize_into(&mut bytes)
        .unwrap();
    let value = Bytes::from(bytes);
    let mut odd = Vec::new();
    for bucket in 0..=BUCKETS {
        let key = Bytes::from(transaction_bitmap_index::encode_row_key(
            BitmapSchema::V2,
            &dimension,
            bucket,
        ));
        if bucket % 2 == 1 {
            odd.push(key.clone());
        }
        mock.insert_row(TX.table_name, key, [(TX.bitmap_column, value.clone())])
            .await;
    }
    let (addr, server) = mock.start().await.unwrap();
    let mut client = BigTableClient::new_local(addr.to_string(), "bench".into())
        .await
        .unwrap()
        .with_cache_progress(|_| {
            Some(CommitterWatermark {
                tx_hi: END,
                checkpoint_hi_inclusive: 0,
                epoch_hi_inclusive: 0,
                timestamp_ms_hi_inclusive: 0,
            })
        });
    let cache = Arc::new(Cache::sharded(256 << 20, 16));
    client.cache = Some(cache.clone());
    let metrics = KvMetrics::new(&Registry::new());
    let outstanding =
        metrics
            .cache_bytes
            .with_label_values(&[TX.table_name, "scan", "sealed", "outstanding"]);
    client.metrics = Some(metrics);
    let source = BigTableBitmapSource::new(client, TX);
    scan(&source, 0..TIP).await;
    scan(&source, TIP..END).await;
    let mut occupied = cache
        .shards
        .iter()
        .filter(|s| s.lock().resident.weight() > 0);
    let shard = occupied.next().unwrap();
    assert!(occupied.next().is_none());
    let fragment = || {
        let mut state = shard.lock();
        for key in &odd {
            state.resident.evict_rows(TX.table_name, key, key);
        }
    };
    let runtime = Handle::current();
    for load in [Load::TipOnly, Load::Cached, Load::Fragmented] {
        mock.clear_read_rows_calls().await;
        if load == Load::Fragmented {
            fragment();
        }
        scan(&source, 0..TIP).await;
        scan(&source, TIP..END).await;
        let expected = if load == Load::Fragmented {
            odd.as_slice()
        } else {
            &[]
        };
        let warmup = mock.read_rows_calls().await;
        assert!(warmup.iter().flat_map(|c| &c.row_keys).eq(expected));
        mock.clear_read_rows_calls().await;
        for workers in [1, 4, 16, 64] {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let mut tip = Samples::default();
                        let mut history = Samples::default();
                        let mut elapsed = Duration::ZERO;
                        let mut calls = 0;
                        while elapsed < duration
                            || (load != Load::TipOnly && history.response.n < 3)
                        {
                            if load == Load::Fragmented {
                                fragment();
                            }
                            let remaining = duration.saturating_sub(elapsed);
                            elapsed += window(
                                &runtime,
                                &source,
                                load,
                                workers,
                                remaining.min(Duration::from_millis(250)),
                                &mut tip,
                                &mut history,
                            );
                            runtime.block_on(async {
                                let reads = mock.read_rows_calls().await;
                                assert!(reads.iter().flat_map(|c| &c.row_keys).eq(expected));
                                calls += reads.len();
                                mock.clear_read_rows_calls().await;
                            });
                        }
                        let readers = usize::from(load != Load::TipOnly);
                        assert_eq!(
                            calls,
                            if load == Load::Fragmented {
                                history.response.n
                            } else {
                                0
                            }
                        );
                        println!(
                            "bitmap load={load:?} tip_workers={workers} history_workers={readers} \
                         elapsed_ms={:.1} read_rows_calls={calls}",
                            elapsed.as_secs_f64() * 1_000.0,
                        );
                        tip.report("tip", elapsed);
                        if readers > 0 {
                            history.report("history", elapsed);
                        }
                    })
                    .join()
                    .unwrap();
            });
        }
    }
    // Force eviction after a single result to isolate the shared plan's
    // outstanding allocations from resident entries and subscriber buffers.
    let mut history = source.scan_bucket_stream(dimension, 0..TIP, ScanDirection::Ascending);
    assert_eq!(history.try_next().await.unwrap().unwrap().0, 0);
    let resident = shard.lock().resident.weight();
    shard.lock().resident.clear();
    let held = outstanding.get();
    assert!(held > 0.0);
    drop(history);
    assert_eq!(outstanding.get(), 0.0);
    assert!(mock.read_rows_calls().await.is_empty());
    println!(
        "bitmap resident_before_clear={resident} undelivered={} outstanding_after_clear={held} outstanding_after_cancel={}",
        super::super::scan::PREFIX_FACTS - 1,
        outstanding.get()
    );
    server.abort();
}
