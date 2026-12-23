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
        hash: IndexHash::default(),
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
async fn oversize_rows_do_not_consume_shadow_capacity() {
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    for (capacity, size) in [(128, 128), (4 << 20, directory::MAX_RECORD)] {
        let shadow = shadow(capacity, Metrics::new(Some(&metrics), "shadow"));
        let row = row(1, size);
        let mut demand = shadow.probe(&scope(), std::slice::from_ref(&row.key));
        demand.resolve(&shadow, Some(&row));
    }
    let count = |event| {
        metrics
            .disk_events
            .with_label_values(&["shadow", event])
            .get()
    };
    assert_eq!((count("oversize"), count("inserts")), (2, 0));
}

#[cfg(disk_cache_serve)]
#[tokio::test]
async fn corrupt_or_misaddressed_records_cannot_answer() {
    let mut scope = scope();
    scope.policy.projection = Projection::Columns(vec!["a".into(), "absent".into(), "b".into()]);
    let ns = namespace(&scope);
    let stats = Stats::default();
    let row = Row::new(
        (
            "key".into(),
            vec![("b".into(), Bytes::new()), ("a".into(), "data".into())],
            i64::MIN,
        ),
        &stats,
    );
    let len = record_len(&ns, &row);
    let mut directory = Directory::<()>::new(4096, 64, &Metrics::default()).unwrap();
    let loc = directory.reserve(0, len, &Metrics::default()).unwrap();
    let other = directory.reserve(0, len, &Metrics::default()).unwrap();
    let checksum = RandomState::new();
    let mut buffer = Vec::new();
    record::encode(&mut buffer, &checksum, loc, &ns, &row);
    assert_eq!(buffer.len(), len);
    let decode = |data: &[u8]| record::decode(data, &checksum, loc, &ns, &row.key, &stats);
    let decoded = decode(&buffer).unwrap();
    assert_eq!(decoded.cells, row.cells);
    assert_eq!(decoded.timestamp, row.timestamp);
    assert_eq!(decoded.weight(), row.weight());
    assert!(record::decode(&buffer, &checksum, other, &ns, &row.key, &stats).is_none());
    assert!(record::decode(&buffer, &checksum, loc, &ns, b"kez", &stats).is_none());
    scope.policy.projection = Projection::Exact(b"filter".to_vec());
    assert!(
        record::decode(
            &buffer,
            &checksum,
            loc,
            &namespace(&scope),
            &row.key,
            &stats
        )
        .is_none()
    );
    for i in 0..len {
        assert!(decode(&buffer[..i]).is_none());
        buffer[i] ^= 1;
        assert!(decode(&buffer).is_none());
        buffer[i] ^= 1;
    }
    // Even a checksum-valid record cannot choose its allocation sizes.
    let cell = 32 + ns.len() + row.key.len();
    for offset in [20, 24, 28, cell, cell + 4] {
        let mut malformed = buffer.clone();
        malformed[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        let hash = checksum.hash_one(&malformed[..len - 8]);
        malformed[len - 8..].copy_from_slice(&hash.to_le_bytes());
        assert!(decode(&malformed).is_none());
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
