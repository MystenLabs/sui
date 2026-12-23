// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

#[cfg(disk_cache_serve)]
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use futures::TryStreamExt;
use prometheus::Registry;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use tokio::time::timeout;
use tonic::Code;
use tonic::Status;

use super::BigTableClient;
use super::KvMetrics;
use super::ReadRowsRequest;
use super::Rows;
use super::TimestampedRow;
use crate::DiskCacheConfig;
use crate::DiskCacheMode;
use crate::DiskCacheMode::{Serve, Shadow};
use crate::bigtable::client::policy::Read;
use crate::bigtable::mock_server::MockBigtableServer;
use crate::bigtable::mock_server::ReadRowsFault;
use crate::bigtable::mock_server::ReadRowsInterruption;
use crate::tables::epochs;

const WAIT: Duration = Duration::from_secs(5);
const MODES: &[Option<DiskCacheMode>] = &[
    None,
    Some(Shadow),
    #[cfg(disk_cache_serve)]
    Some(Serve),
];

async fn wait_for(ready: impl Fn() -> bool) {
    timeout(WAIT, async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

fn row(epoch: u64) -> TimestampedRow {
    (
        epochs::encode_key(epoch).into(),
        vec![("e".into(), Bytes::new()), ("v".into(), "value".into())],
        epoch as i64 * 1000,
    )
}

struct Fixture {
    mock: MockBigtableServer,
    server: tokio::task::JoinHandle<()>,
    client: BigTableClient,
    mode: &'static str,
    columns: Option<&'static [&'static str]>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new(mode: Option<DiskCacheMode>, active_epoch: u64) -> Self {
        // No row fits in L1, but compatible readers can still join a pending wire.
        Self::with_l1(mode, active_epoch, 1).await
    }

    async fn with_l1(mode: Option<DiskCacheMode>, active_epoch: u64, capacity: usize) -> Self {
        let mut fixture = Self::with_device(mode, capacity, true).await;
        fixture.advance(active_epoch);
        // A stalled read can span several independent mock and subscriber waits.
        #[cfg(disk_cache_serve)]
        fixture.set_disk_read_timeout(Duration::from_secs(60));
        fixture
    }

    #[cfg(disk_cache_serve)]
    fn set_disk_read_timeout(&mut self, timeout: Duration) {
        let cache = Arc::get_mut(self.client.cache.as_mut().unwrap()).unwrap();
        cache.disk_read_timeout = timeout;
    }

    async fn with_device(mode: Option<DiskCacheMode>, capacity: usize, available: bool) -> Self {
        let mock = MockBigtableServer::new();
        for epoch in [1, 3] {
            mock.insert_row_at(
                epochs::NAME,
                epochs::encode_key(epoch),
                [("v", "value".into()), ("e", Bytes::new())],
                epoch as i64 * 1000,
            )
            .await;
        }
        let (addr, server) = mock.start().await.unwrap();
        let mut client = BigTableClient::new_local(addr.to_string(), "test".into())
            .await
            .unwrap();
        client.metrics = Some(KvMetrics::new(&Registry::new()));
        client = client.with_read_cache(capacity);
        if let Some(mode) = mode {
            let directory = matches!(mode, Serve).then(|| tempfile::tempdir().unwrap());
            let subdirectory = if available { "" } else { "missing" };
            client = client
                .with_disk_cache(DiskCacheConfig {
                    mode,
                    path: directory.as_ref().map(|dir| dir.path().join(subdirectory)),
                    capacity_bytes: 4 << 20,
                    index_capacity_bytes: 64 << 10,
                })
                .unwrap();
            if directory.is_some() {
                let metrics = client.metrics.as_ref().unwrap();
                let ready = metrics.disk_state.with_label_values(&["serve", "ready"]);
                let failed = metrics
                    .disk_events
                    .with_label_values(&["serve", "open_errors"]);
                wait_for(|| ready.get() == 1.0 || failed.get() == 1).await;
                assert_eq!(failed.get(), u64::from(!available));
            }
        }
        let mode = match mode {
            None => "disabled",
            Some(Shadow) => "shadow",
            Some(Serve) => "serve",
        };
        Self {
            mock,
            server,
            client,
            mode,
            columns: None,
        }
    }

    fn advance(&mut self, epoch: u64) {
        self.client = self.client.clone().with_cache_progress(move |_| {
            Some(CommitterWatermark {
                epoch_hi_inclusive: epoch,
                checkpoint_hi_inclusive: epoch * 100,
                ..Default::default()
            })
        });
    }

    fn request(&self, ids: &[u64]) -> ReadRowsRequest {
        self.client.build_multi_get_request(
            epochs::NAME,
            ids.iter().copied().map(epochs::encode_key).collect(),
            self.columns.map(BigTableClient::column_filter),
        )
    }

    async fn open(&mut self, ids: &[u64]) -> Rows {
        let request = self.request(ids);
        self.client
            .typed_read(epochs::NAME, request, Read::Points)
            .await
            .unwrap()
            .boxed()
    }

    async fn read(&mut self, ids: &[u64]) -> Vec<TimestampedRow> {
        self.open(ids).await.try_collect().await.unwrap()
    }

    async fn assert_requests(&self, batches: &[&[u64]]) {
        let expected: Vec<_> = batches.iter().map(|ids| self.request(ids)).collect();
        assert_eq!(self.mock.read_rows_requests().await, expected);
    }

    async fn wait_for_inserts(&self, count: u64) {
        if self.mode == "serve" {
            wait_for(|| self.event("inserts") >= count).await;
            assert_eq!(self.event("inserts"), count);
        }
    }

    fn event(&self, event: &str) -> u64 {
        self.client
            .metrics
            .as_ref()
            .unwrap()
            .disk_events
            .with_label_values(&[self.mode, event])
            .get()
    }
}

#[tokio::test]
async fn shadow_counts_a_joined_resumed_batch_once_and_still_reads_every_hit() {
    let mut f = Fixture::new(Some(Shadow), 5).await;
    let batch = &[1, 3];
    let expected = [row(1), row(3)];
    assert_eq!(f.read(batch).await, expected);
    f.mock
        .interrupt_next_read_rows(ReadRowsInterruption {
            after_rows: 1,
            fault: ReadRowsFault::Fail(Status::unavailable("retry")),
        })
        .await;
    let first = f.open(&[3, 1, 1]).await;
    assert_eq!(f.read(batch).await, expected);
    assert_eq!(first.try_collect::<Vec<_>>().await.unwrap(), expected);
    f.assert_requests(&[batch, batch, &[3]]).await;
    assert_eq!(f.event("miss_batches"), 1);
    assert_eq!(f.event("remaining_keys"), 2);
    assert_eq!(f.event("full_batches"), 1);
    assert_eq!(f.event("hit_keys"), 2);
    assert_eq!(f.event("hit_row_bytes"), 2 * (8 + 2 + 5));
    assert_eq!(f.event("inserts"), 2);
}

#[tokio::test]
async fn active_keys_stay_on_the_wire_until_a_final_sealed_read() {
    for &mode in MODES {
        let mut f = Fixture::new(mode, 3).await;
        let batch = &[1, 3];
        assert_eq!(f.read(batch).await, [row(1), row(3)]);
        f.wait_for_inserts(1).await;
        assert_eq!(f.read(batch).await, [row(1), row(3)]);
        if matches!(mode, Some(Shadow)) {
            assert_eq!(f.event("bypass_keys"), 2);
            assert_eq!(f.event("inserts"), 1);
            assert_eq!(f.event("partial_batches"), 1);
            assert_eq!(f.event("remaining_keys"), 3);
        }

        f.mock
            .insert_row_at(
                epochs::NAME,
                epochs::encode_key(3),
                [("v", "sealed".into()), ("e", Bytes::new())],
                4_000,
            )
            .await;
        f.advance(4);
        let mut sealed = row(3);
        sealed.1[1].1 = "sealed".into();
        sealed.2 = 4_000;
        assert_eq!(f.read(&[3]).await, [sealed.clone()]);
        f.wait_for_inserts(2).await;
        if matches!(mode, Some(Shadow)) {
            assert_eq!(f.event("inserts"), 2);
            assert_eq!(f.event("full_batches"), 0);
        }
        assert_eq!(f.read(&[3]).await, [sealed]);
        if matches!(mode, Some(Serve)) {
            f.assert_requests(&[batch, &[3], &[3]]).await;
        } else {
            f.assert_requests(&[batch, batch, &[3], &[3]]).await;
            if matches!(mode, Some(Shadow)) {
                assert_eq!(f.event("full_batches"), 1);
            }
        }
    }
}

#[tokio::test]
async fn exact_columns_distinguish_omitted_cells_empty_values_and_absent_rows() {
    let batch = &[1, 2, 3, 4];
    let empty = |epoch| {
        let (key, _, timestamp) = row(epoch);
        (
            key,
            vec![(Bytes::from_static(b"e"), Bytes::new())],
            timestamp,
        )
    };
    for &mode in MODES {
        let mut f = Fixture::new(mode, 5).await;
        f.columns = Some(&["e", "missing"]);
        assert_eq!(f.read(batch).await, [empty(1), empty(3)]);
        f.wait_for_inserts(2).await;
        assert_eq!(f.read(&[4, 3, 1, 2, 1]).await, [empty(1), empty(3)]);
        if matches!(mode, Some(Shadow)) {
            assert_eq!(f.event("absent_keys"), 4);
            assert_eq!(f.event("remaining_keys"), 6);
            assert_eq!(f.event("partial_batches"), 1);
            assert_eq!(f.event("hit_row_bytes"), 2 * (8 + 1));
        }
        if matches!(mode, Some(Serve)) {
            assert_eq!(f.read(&[3, 1, 3]).await, [empty(1), empty(3)]);
            f.assert_requests(&[batch, &[2, 4]]).await;
            assert_eq!(f.event("hit_keys"), 4);
            assert_eq!(f.event("inserts"), 2);
        } else {
            f.assert_requests(&[batch, batch]).await;
        }

        // The returned cells are identical, but the requested projections are not.
        f.mock.clear_read_rows_calls().await;
        f.columns = Some(&["e"]);
        assert_eq!(f.read(&[1]).await, [empty(1)]);
        f.assert_requests(&[&[1]]).await;
        if matches!(mode, Some(Shadow)) {
            assert_eq!(f.event("miss_batches"), 2);
            assert_eq!(f.event("inserts"), 3);
        }
        f.mock.clear_read_rows_calls().await;
        f.columns = None;
        assert_eq!(f.read(&[1]).await, [row(1)]);
        f.assert_requests(&[&[1]]).await;
    }
}

#[tokio::test]
async fn shadow_does_not_credit_cancelled_or_truncated_batches() {
    let mut f = Fixture::new(Some(Shadow), 5).await;
    let batch = &[1, 3];
    assert_eq!(f.read(batch).await, [row(1), row(3)]);
    let mut cancelled = f.open(&[1, 3, 4]).await;
    assert_eq!(cancelled.try_next().await.unwrap(), Some(row(1)));
    drop(cancelled);
    f.mock
        .interrupt_next_read_rows(ReadRowsInterruption {
            after_rows: 1,
            fault: ReadRowsFault::Incomplete,
        })
        .await;
    let mut truncated = f.open(batch).await;
    assert_eq!(truncated.try_next().await.unwrap(), Some(row(1)));
    let error = truncated.try_next().await.unwrap_err();
    assert_eq!(error.downcast::<Status>().unwrap().code(), Code::DataLoss);
    f.assert_requests(&[batch, &[1, 3, 4], batch]).await;
    assert_eq!(f.event("hit_keys"), 0);
    assert_eq!(f.event("hit_row_bytes"), 0);
    assert_eq!(f.event("full_batches"), 0);
    assert_eq!(f.event("partial_batches"), 0);
    assert_eq!(f.event("miss_batches"), 1);
    assert_eq!(f.event("remaining_keys"), 2);
    assert_eq!(f.event("absent_keys"), 0);
}

#[tokio::test]
async fn a_failed_suffix_is_not_an_absence_and_retries_resume_the_physical_batch() {
    for &mode in MODES {
        let mut f = Fixture::new(mode, 6).await;
        f.mock
            .insert_row_at(
                epochs::NAME,
                epochs::encode_key(5),
                [("v", "value".into()), ("e", Bytes::new())],
                5_000,
            )
            .await;
        assert_eq!(f.read(&[1]).await, [row(1)]);
        f.wait_for_inserts(1).await;
        let batch = &[1, 3, 5];
        let serving = matches!(mode, Some(Serve));
        let gate = f
            .mock
            .pause_next_read_rows(Some(usize::from(!serving)))
            .await;
        let mut failed = f.open(batch).await;
        gate.wait_for_arrival().await;
        assert_eq!(failed.try_next().await.unwrap(), Some(row(1)));
        gate.fail(Status::permission_denied("suffix denied"));
        let error = failed
            .try_next()
            .await
            .unwrap_err()
            .downcast::<Status>()
            .unwrap();
        assert_eq!(error.code(), Code::PermissionDenied);
        assert_eq!(error.message(), "suffix denied");
        assert!(failed.next().await.is_none());

        f.mock
            .interrupt_next_read_rows(ReadRowsInterruption {
                after_rows: 1,
                fault: ReadRowsFault::Fail(Status::unavailable("retry")),
            })
            .await;
        assert_eq!(f.read(batch).await, [row(1), row(3), row(5)]);
        if serving {
            f.wait_for_inserts(3).await;
            assert_eq!(f.read(batch).await, [row(1), row(3), row(5)]);
            f.assert_requests(&[&[1], &[3, 5], &[3, 5], &[5]]).await;
        } else {
            f.assert_requests(&[&[1], batch, batch, &[3, 5]]).await;
        }
    }
}

#[cfg(disk_cache_serve)]
mod serve {
    use std::ops::Bound::{Excluded, Included};
    use std::time::Instant;

    use futures::FutureExt;
    use prost::Message;
    use tokio::sync::oneshot;

    use super::super::{Policy, Projection};
    use super::*;
    use crate::tables::packages;

    impl Fixture {
        fn evict(&self, table: &str, key: &Bytes) {
            for shard in &self.client.cache.as_ref().unwrap().shards {
                shard.lock().resident.evict_rows(table, key, key);
            }
        }

        async fn wait_for_batch_joins(&self, count: u64) {
            let joins = self
                .client
                .metrics
                .as_ref()
                .unwrap()
                .cache_events
                .with_label_values(&[epochs::NAME, "batch", "sealed", "join"]);
            wait_for(|| joins.get() >= count).await;
        }

        async fn stall_read(&mut self, ids: &[u64]) -> (Rows, oneshot::Sender<()>) {
            let (release, arrival) = self.client.cache.as_ref().unwrap().gate_disk_read();
            let rows = self.open(ids).await;
            timeout(WAIT, arrival).await.unwrap().unwrap();
            (rows, release)
        }
    }

    #[tokio::test]
    async fn disk_hits_count_towards_the_logical_point_total() {
        let mut f = Fixture::new(Some(Serve), 5).await;
        assert_eq!(f.read(&[1]).await, [row(1)]);
        f.wait_for_inserts(1).await;
        assert_eq!(f.read(&[1]).await, [row(1)]);
        let events = &f.client.metrics.as_ref().unwrap().cache_events;
        for event in ["miss", "hit"] {
            assert_eq!(
                events
                    .with_label_values(&[epochs::NAME, "point", "sealed", event])
                    .get(),
                1,
                "{event}"
            );
        }
        f.assert_requests(&[&[1]]).await;
    }

    #[tokio::test]
    async fn only_the_residual_lead_is_independently_joinable() {
        let mut f = Fixture::new(Some(Serve), 5).await;
        assert_eq!(f.read(&[1]).await, [row(1)]);
        f.wait_for_inserts(1).await;
        let wire = f.mock.pause_next_read_rows(None).await;
        let original = f.open(&[4, 1, 3, 1]).await;
        wire.wait_for_arrival().await;
        let identical = f.open(&[1, 3, 4]).await;
        f.wait_for_batch_joins(2).await;
        let lead = f.open(&[3]).await;
        // Matching the physical keys alone cannot grant access to the tail.
        let tail = f.mock.pause_next_read_rows(None).await;
        let overlap = f.open(&[3, 4]).await;
        tail.wait_for_arrival().await;
        f.assert_requests(&[&[1], &[3, 4], &[4]]).await;
        tail.release();
        wire.release();
        for reader in [original, identical] {
            assert_eq!(
                reader.try_collect::<Vec<_>>().await.unwrap(),
                [row(1), row(3)]
            );
        }
        for reader in [lead, overlap] {
            assert_eq!(reader.try_collect::<Vec<_>>().await.unwrap(), [row(3)]);
        }
    }

    #[tokio::test]
    async fn expired_batch_budget_skips_even_the_first_disk_candidate() {
        let mut f = Fixture::new(Some(Serve), 5).await;
        assert_eq!(f.read(&[1]).await, [row(1)]);
        f.wait_for_inserts(1).await;
        f.set_disk_read_timeout(Duration::ZERO);
        assert_eq!(f.read(&[1]).await, [row(1)]);
        assert_eq!(f.event("deadline_skips"), 1);
        assert_eq!(f.event("reads"), 0);
        f.assert_requests(&[&[1], &[1]]).await;
    }

    #[tokio::test]
    async fn a_batch_refills_after_hitting_the_shared_byte_limit() {
        let mut f = Fixture::new(Some(Serve), 5).await;
        let batch = &[1, 3];
        assert_eq!(f.read(batch).await, [row(1), row(3)]);
        f.wait_for_inserts(2).await;
        // Only one of the two 128-byte records can be in flight.
        f.client
            .cache
            .as_ref()
            .unwrap()
            .reserve_disk_read_budget_except(128);
        let (rows, release) = f.stall_read(batch).await;
        drop(release);
        assert_eq!(
            rows.try_collect::<Vec<_>>().await.unwrap(),
            [row(1), row(3)]
        );
        f.assert_requests(&[batch]).await;
        assert_eq!(f.event("hit_keys"), 2);
        assert_eq!(f.event("read_drops"), 0);
    }

    #[tokio::test]
    async fn stalled_load_is_shared_and_rechecks_resident_and_pending_answers() {
        let mut f = Fixture::with_l1(Some(Serve), 5, 64 << 10).await;
        assert_eq!(f.read(&[1]).await, [row(1)]);
        f.wait_for_inserts(1).await;
        f.evict(epochs::NAME, &row(1).0);
        let batch = &[1, 3, 4];
        let (first, release) = f.stall_read(batch).await;
        let second = f.open(batch).await;
        let cancelled = f.open(&[1, 2]).await;
        assert_eq!(f.event("reads"), 1);
        assert_eq!(f.event("read_joins"), 2);
        drop(cancelled);

        assert_eq!(timeout(WAIT, f.read(&[3])).await.unwrap(), [row(3)]);
        let gate = f.mock.pause_next_read_rows(None).await;
        let pending = f.open(&[4]).await;
        gate.wait_for_arrival().await;
        drop(release);
        f.wait_for_batch_joins(2).await;
        drop(pending);
        gate.release();
        for reader in [first, second] {
            assert_eq!(
                reader.try_collect::<Vec<_>>().await.unwrap(),
                [row(1), row(3)]
            );
        }
        assert_eq!(f.read(&[1, 3]).await, [row(1), row(3)]);
        assert_eq!(f.event("reads"), 1);
        f.assert_requests(&[&[1], &[3], &[4]]).await;
    }

    #[tokio::test]
    async fn stalled_load_falls_back_without_waiting_for_disk_and_cancellation_stops_the_wire() {
        let mut f = Fixture::new(Some(Serve), 5).await;
        f.set_disk_read_timeout(Duration::from_millis(10));
        assert_eq!(f.read(&[1]).await, [row(1)]);
        f.wait_for_inserts(1).await;
        let gate = f.mock.pause_next_read_rows(Some(1)).await;
        let (mut reader, release) = f.stall_read(&[1, 3]).await;
        gate.wait_for_arrival().await;
        assert_eq!(reader.try_next().await.unwrap(), Some(row(1)));
        assert_eq!(f.event("timeouts"), 1);
        drop(reader);
        gate.wait_for_drop().await;
        drop(release);
        f.assert_requests(&[&[1], &[1, 3]]).await;
    }

    #[tokio::test]
    async fn a_lazy_scan_defers_its_suffix_and_never_uses_the_disk_tier() {
        let mut f = Fixture::with_l1(Some(Serve), 5, 64 << 10).await;
        let table = packages::NAME;
        let keys = [1, 2, 3].map(|v| Bytes::from(packages::encode_key(&[7; 32], v)));
        for key in &keys {
            f.mock
                .insert_row(table, key.clone(), [("v", "value".into())])
                .await;
        }
        let points =
            f.client
                .build_multi_get_request(table, vec![keys[0].to_vec(), keys[1].to_vec()], None);
        let warm = f
            .client
            .typed_read(table, points, Read::Points)
            .await
            .unwrap();
        assert_eq!(
            warm.map_ok(|r| r.0).try_collect::<Vec<_>>().await.unwrap(),
            keys[..2]
        );
        f.wait_for_inserts(2).await;
        f.evict(table, &keys[1]);
        f.mock.clear_read_rows_calls().await;

        let request = f.client.range_scan_request(
            table,
            Included(keys[0].clone()),
            Included(keys[2].clone()),
            3,
            false,
            None,
        );
        let cache = f.client.cache.as_ref().unwrap().clone();
        let starts = cache.started_scans();
        let mut scan = f
            .client
            .typed_read(table, request.clone(), Read::Scan(Some(10)))
            .await
            .unwrap()
            .map_ok(|r| r.0)
            .boxed();
        assert_eq!(scan.try_next().await.unwrap(), Some(keys[0].clone()));
        assert_eq!(cache.started_scans(), starts);
        assert_eq!(scan.try_collect::<Vec<_>>().await.unwrap(), keys[1..]);
        let suffix = f.client.range_scan_request(
            table,
            Excluded(keys[0].clone()),
            Included(keys[2].clone()),
            2,
            false,
            None,
        );
        let bypass = f
            .client
            .typed_read(table, request.clone(), Read::Scan(None))
            .await
            .unwrap();
        assert_eq!(
            bypass
                .map_ok(|r| r.0)
                .try_collect::<Vec<_>>()
                .await
                .unwrap(),
            keys
        );
        // A row seen only in the scan and bypass must still be a cold point.
        f.evict(table, &keys[2]);
        let cold = f
            .client
            .build_multi_get_request(table, vec![keys[2].to_vec()], None);
        let point = f
            .client
            .typed_read(table, cold.clone(), Read::Points)
            .await
            .unwrap();
        assert_eq!(
            point.map_ok(|r| r.0).try_collect::<Vec<_>>().await.unwrap(),
            keys[2..]
        );
        f.wait_for_inserts(3).await;
        assert_eq!(f.mock.read_rows_requests().await, [suffix, request, cold]);
        assert_eq!(f.event("reads"), 0);
    }

    #[tokio::test]
    async fn missing_device_keeps_bigtable_available() {
        let mut f = Fixture::with_device(Some(Serve), 1, false).await;
        f.advance(5);
        for _ in 0..2 {
            assert_eq!(f.read(&[1]).await, [row(1)]);
        }
        f.assert_requests(&[&[1], &[1]]).await;
        assert_eq!(f.event("write_drops"), 2);
        for gauge in ["directory_bytes", "slots", "ready"] {
            let state = &f.client.metrics.as_ref().unwrap().disk_state;
            assert_eq!(state.with_label_values(&["serve", gauge]).get(), 0.0);
        }
    }

    #[tokio::test]
    async fn cancelling_during_disk_wait_keeps_the_served_prefix_hit() {
        let mut f = Fixture::with_l1(Some(Serve), 5, 64 << 10).await;
        assert_eq!(f.read(&[1, 3]).await, [row(1), row(3)]);
        f.wait_for_inserts(2).await;
        f.evict(epochs::NAME, &row(3).0);
        let (mut rows, release) = f.stall_read(&[1, 3]).await;
        assert_eq!(rows.try_next().await.unwrap(), Some(row(1)));
        drop(rows);
        let events = &f.client.metrics.as_ref().unwrap().cache_events;
        assert_eq!(
            events
                .with_label_values(&[epochs::NAME, "batch", "sealed", "hit"])
                .get(),
            1
        );
        drop(release);
    }

    #[tokio::test]
    async fn promotion_uses_the_same_resident_budget_and_preserves_a_ready_prefix() {
        // Only one of the rows fits in L1.
        let mut f = Fixture::with_l1(Some(Serve), 5, 16 << 10).await;
        for epoch in [1, 3] {
            let value = Bytes::from(vec![0; 9000]);
            f.mock
                .insert_row(epochs::NAME, epochs::encode_key(epoch), [("v", value)])
                .await;
        }
        let third = f.read(&[3]).await;
        let first = f.read(&[1]).await;
        f.wait_for_inserts(2).await;
        let (mut rows, release) = f.stall_read(&[1, 3]).await;
        let prefix = rows.try_next().now_or_never();
        drop(release);
        assert_eq!(prefix.unwrap().unwrap().as_ref(), first.first());
        assert_eq!(rows.try_collect::<Vec<_>>().await.unwrap(), third);
        assert_eq!(f.read(&[3]).await, third);
        assert_eq!(f.event("reads"), 1);
        f.assert_requests(&[&[3], &[1]]).await;
    }

    #[tokio::test]
    async fn a_hundred_resident_keys_can_eliminate_one_wire_with_32_read_slots() {
        let mut f = Fixture::new(Some(Serve), 100).await;
        let ids: Vec<_> = (0..100).collect();
        for &epoch in &ids {
            let key = epochs::encode_key(epoch);
            f.mock
                .insert_row(epochs::NAME, key.clone(), [("v", key.into())])
                .await;
        }
        let cold = f.read(&ids).await;
        assert_eq!(cold.len(), 100);
        f.wait_for_inserts(100).await;
        assert_eq!(f.read(&ids).await, cold);
        f.assert_requests(&[&ids]).await;
        assert_eq!(f.event("read_drops"), 0);
        assert_eq!(f.event("hit_keys"), 100);
    }

    #[tokio::test]
    async fn residual_splits_respect_both_wire_limits() {
        for (count, size) in [(10_002u32, 4), (8_300, 61)] {
            let f = Fixture::new(Some(Serve), 5).await;
            let keys: Vec<_> = (0..count)
                .map(|i| {
                    let mut key = vec![0; size];
                    key[..4].copy_from_slice(&i.to_be_bytes());
                    key
                })
                .collect();
            f.mock
                .insert_row("rows", keys[0].clone(), [("v", "first".into())])
                .await;
            let first = f
                .open_raw(vec![keys[0].clone()])
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            f.wait_for_inserts(1).await;
            f.mock.clear_read_rows_calls().await;
            assert_eq!(
                f.open_raw(keys.clone())
                    .try_collect::<Vec<_>>()
                    .await
                    .unwrap(),
                first
            );
            let requests = f.mock.read_rows_requests().await;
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

    impl Fixture {
        fn open_raw(&self, keys: Vec<Vec<u8>>) -> Rows {
            let request = self.client.build_multi_get_request("rows", keys, None);
            self.client.cache.as_ref().unwrap().read(
                &self.client,
                "rows",
                request,
                Policy::immutable(Projection::All),
            )
        }
    }

    #[tokio::test]
    #[ignore = "Loopback mock and page cache; not a device benchmark"]
    async fn disk_overhead() {
        for (name, mode, available, ram, width) in [
            ("RAM-only", None, true, 1, 4),
            ("shadow", Some(Shadow), true, 1, 4),
            ("disk", Some(Serve), true, 1, 4),
            ("partial", Some(Serve), true, 1, 5),
            ("unavailable", Some(Serve), false, 1, 4),
            ("L1", None, true, 1 << 20, 4),
            ("L1+disk", Some(Serve), true, 1 << 20, 4),
        ] {
            let f = Fixture::with_device(mode, ram, available).await;
            for key in 0..4 {
                f.mock
                    .insert_row("rows", vec![key], [("v", Bytes::from(vec![key; 2000]))])
                    .await;
            }
            let mut first = Vec::new();
            let mut total = Vec::new();
            for i in 0..=200 {
                let keys = (0..width).map(|key| vec![key]).collect();
                let start = Instant::now();
                let mut rows = f.open_raw(keys);
                assert_eq!(rows.try_next().await.unwrap().unwrap().0, &[0u8][..]);
                let head = start.elapsed();
                assert_eq!(rows.try_collect::<Vec<_>>().await.unwrap().len(), 3);
                let elapsed = start.elapsed();
                if i == 0 {
                    if available {
                        f.wait_for_inserts(4).await;
                    }
                    f.mock.clear_read_rows_calls().await;
                    continue;
                }
                first.push(head);
                total.push(elapsed);
            }
            first.sort_unstable();
            total.sort_unstable();
            let calls = f.mock.read_rows_requests().await;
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
                f.event("reads"),
                f.event("hit_keys"),
                f.event("timeouts"),
                f.event("written_bytes")
            );
        }
    }
}
