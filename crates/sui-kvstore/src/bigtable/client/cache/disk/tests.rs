// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::Instant;

use super::*;
use crate::bigtable::client::cache::{Policy, Stats};

fn scope() -> Scope {
    Scope {
        table: "rows".into(),
        policy: Policy::immutable(Projection::All),
        stats: Stats::default(),
        retry: Default::default(),
    }
}

fn row(key: u8, size: usize) -> Arc<Row> {
    Row::new(
        (
            Bytes::from(vec![key]),
            vec![(Bytes::from_static(b"q"), Bytes::from(vec![key; size]))],
            -5,
        ),
        &Stats::default(),
    )
}

fn shadow(capacity: u64, metrics: Metrics) -> Shadow {
    Shadow {
        directory: Mutex::new(Directory::new(capacity, 4096, &metrics).unwrap()),
        hash: RandomState::new(),
        tag: RandomState::new(),
        metrics,
    }
}

#[tokio::test]
async fn shadow_hits_do_not_move_the_cursor_or_refresh_a_record() {
    let scope = scope();
    let shadow = shadow(128, Metrics::default());
    for (key, hit) in [(1, false), (2, false), (1, true), (3, false), (1, false)] {
        let row = row(key, 1);
        assert_eq!(record_len(&namespace(&scope), &row), 64);
        let mut demand = shadow.probe(&scope, std::slice::from_ref(&row.key));
        assert_eq!(matches!(demand.probes[0], Probe::Hit), hit);
        demand.resolve(&shadow, Some(&row));
    }
}

#[tokio::test]
#[ignore = "CPU microbenchmark; no transport or file I/O"]
async fn shadow_overhead() {
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    let scope = scope();
    let shadow = shadow(1 << 20, Metrics::new(Some(&metrics), "shadow"));
    let rows: Vec<_> = (0..32).map(|i| row(i, 2000)).collect();
    let keys: Vec<_> = rows.iter().map(|r| r.key.clone()).collect();
    let start = Instant::now();
    for _ in 0..10_000 {
        let mut demand = shadow.probe(&scope, &keys);
        for row in &rows {
            demand.resolve(&shadow, Some(row));
        }
    }
    println!(
        "shadow probe + resolution, warm 32-key batches: {} ns/key",
        start.elapsed().as_nanos() / 320_000
    );
}
