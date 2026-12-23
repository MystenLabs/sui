// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use bytes::Bytes;
use futures::StreamExt;
use futures::TryStreamExt;
use prometheus::Registry;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use tonic::Code;
use tonic::Status;

use super::BigTableClient;
use super::KvMetrics;
use super::ReadRowsRequest;
use super::Rows;
use super::TimestampedRow;
use crate::DiskCacheConfig;
use crate::DiskCacheMode;
use crate::bigtable::client::policy::Read;
use crate::bigtable::mock_server::MockBigtableServer;
use crate::bigtable::mock_server::ReadRowsFault;
use crate::bigtable::mock_server::ReadRowsInterruption;
use crate::tables::epochs;

fn shadow() -> DiskCacheConfig {
    DiskCacheConfig {
        mode: DiskCacheMode::Shadow,
        capacity_bytes: 4096,
        index_capacity_bytes: 64,
    }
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
    async fn new(disk: DiskCacheConfig, active_epoch: u64) -> Self {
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
        let mode = match &disk.mode {
            DiskCacheMode::Shadow => "shadow",
        };
        // No row fits in L1, but compatible readers can still join a pending wire.
        let client = client.with_read_cache(1).with_disk_cache(disk).unwrap();
        let mut fixture = Self {
            mock,
            server,
            client,
            mode,
            columns: None,
        };
        fixture.advance(active_epoch);
        fixture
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
    let mut f = Fixture::new(shadow(), 5).await;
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
async fn shadow_keeps_active_keys_on_the_wire_until_a_final_sealed_read() {
    let mut f = Fixture::new(shadow(), 3).await;
    let batch = &[1, 3];
    for _ in 0..2 {
        assert_eq!(f.read(batch).await, [row(1), row(3)]);
    }
    assert_eq!(f.event("bypass_keys"), 2);
    assert_eq!(f.event("inserts"), 1);
    assert_eq!(f.event("partial_batches"), 1);
    assert_eq!(f.event("remaining_keys"), 3);
    f.advance(4);
    assert_eq!(f.read(&[3]).await, [row(3)]);
    assert_eq!(f.event("inserts"), 2);
    assert_eq!(f.event("full_batches"), 0);
    assert_eq!(f.read(&[3]).await, [row(3)]);
    assert_eq!(f.event("full_batches"), 1);
    f.assert_requests(&[batch, batch, &[3], &[3]]).await;
}

#[tokio::test]
async fn shadow_distinguishes_requested_columns_empty_values_and_absent_rows() {
    let mut f = Fixture::new(shadow(), 5).await;
    f.columns = Some(&["e", "missing"]);
    let batch = &[1, 2, 3, 4];
    let empty = |epoch| {
        let (key, _, timestamp) = row(epoch);
        (
            key,
            vec![(Bytes::from_static(b"e"), Bytes::new())],
            timestamp,
        )
    };
    for _ in 0..2 {
        assert_eq!(f.read(batch).await, [empty(1), empty(3)]);
    }
    f.assert_requests(&[batch, batch]).await;
    assert_eq!(f.event("absent_keys"), 4);
    assert_eq!(f.event("remaining_keys"), 6);
    assert_eq!(f.event("partial_batches"), 1);
    assert_eq!(f.event("hit_row_bytes"), 2 * (8 + 1));
    f.mock.clear_read_rows_calls().await;
    f.columns = Some(&["e"]);
    assert_eq!(f.read(&[1]).await, [empty(1)]);
    f.assert_requests(&[&[1]]).await;
    assert_eq!(f.event("miss_batches"), 2);
    assert_eq!(f.event("inserts"), 3);
}

#[tokio::test]
async fn shadow_does_not_credit_cancelled_or_truncated_batches() {
    let mut f = Fixture::new(shadow(), 5).await;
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
