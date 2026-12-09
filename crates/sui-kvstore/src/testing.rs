// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Reusable test utilities for the BigTable KV Store.
//!
//! Provides a self-contained BigTable emulator lifecycle (spawn, table creation, teardown)
//! for use in integration tests across crates.
//!
//! Requires `gcloud`, `cbt`, and the BigTable emulator on PATH.

use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use futures::future::try_join_all;
use tokio::process::Command as TokioCommand;

#[cfg(any(test, feature = "testing"))]
use sui_types::full_checkpoint_content::Checkpoint;

pub const INSTANCE_ID: &str = "bigtable_test_instance";

const CBTEMULATOR: &str = "platform/bigtable-emulator/cbtemulator";

/// Without `-creds`, `cbt` starts `gcloud` to look up credentials. The emulator does not check
/// credentials, so an empty credentials file avoids that cost.
const CBT_EMULATOR_ARGS: [&str; 2] = ["-creds", "/dev/null"];

/// New tables must be added here when introduced. The indexer will fail to write to missing
/// tables, so test failures will signal when this list needs updating.
pub const TABLES: &[&str] = &[
    crate::tables::transaction_bitmap_index::NAME,
    crate::tables::transaction_bitmap_index::NAME_V2,
    crate::tables::event_bitmap_index::NAME,
    crate::tables::event_bitmap_index::NAME_V2,
    crate::tables::objects::NAME,
    crate::tables::object_versions_by_checkpoint::NAME,
    crate::tables::objects_v2::NAME,
    crate::tables::transactions::NAME,
    crate::tables::checkpoints::NAME,
    crate::tables::checkpoints_by_digest::NAME,
    crate::tables::watermarks::NAME,
    crate::tables::epochs::NAME,
    crate::tables::protocol_configs::NAME,
    crate::tables::protocol_configs_v2::NAME,
    crate::tables::packages::NAME,
    crate::tables::packages_by_id::NAME,
    crate::tables::packages_by_checkpoint::NAME,
    crate::tables::system_packages::NAME,
    crate::tables::tx_seq_digest::NAME,
];

/// A self-contained BigTable emulator process.
/// Spawns the emulator on a random port.
/// The emulator process is killed when this struct is dropped.
pub struct BigTableEmulator {
    child: Child,
    host: String,
}

impl BigTableEmulator {
    pub fn start() -> Result<Self> {
        let port = get_available_port();
        let child = Command::new(cbtemulator_path())
            .arg(format!("-port={port}"))
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .context("Failed to spawn BigTable emulator")?;

        let host = format!("localhost:{port}");
        let mut emulator = Self { child, host };
        emulator.wait_until_listening(port)?;
        Ok(emulator)
    }

    /// The emulator accepts requests only after it binds its port, so callers that send requests
    /// right after `start` would otherwise get connection errors.
    fn wait_until_listening(&mut self, port: u16) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if TcpStream::connect(("localhost", port)).is_ok() {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait()? {
                bail!("BigTable emulator exited before listening: {status}");
            }
            if Instant::now() > deadline {
                bail!("BigTable emulator did not listen on port {port} within 30 seconds");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn host(&self) -> &str {
        &self.host
    }
}

impl Drop for BigTableEmulator {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Bind to an ephemeral port and return it. The port is moved into TIME_WAIT so the OS
/// reserves it briefly, allowing the caller to reuse it with SO_REUSEADDR.
pub(crate) fn get_available_port() -> u16 {
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("Failed to bind to ephemeral port");
    let addr = listener.local_addr().expect("Failed to get local address");
    let _sender = std::net::TcpStream::connect(addr).expect("Failed to connect to ephemeral port");
    let _incoming = listener.accept().expect("Failed to accept connection");
    addr.port()
}

/// Resolve the path to `cbtemulator` relative to the gcloud SDK root.
/// Works regardless of whether gcloud was installed via apt, brew, or the standalone installer.
pub fn cbtemulator_path() -> PathBuf {
    let sdk_root = sdk_root_from_path().unwrap_or_else(sdk_root_from_gcloud);
    let path = sdk_root.join(CBTEMULATOR);
    assert!(
        path.exists(),
        "cbtemulator not found at {path:?} — run: gcloud components install bigtable"
    );
    path
}

/// The SDK root is the parent of the `bin` directory that holds the real `gcloud` executable.
/// Finding it this way avoids starting `gcloud`, a Python program that takes a noticeable
/// fraction of a second of CPU.
fn sdk_root_from_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let gcloud = std::env::split_paths(&path)
        .map(|dir| dir.join("gcloud"))
        .find(|candidate| candidate.is_file())?;
    let sdk_root = gcloud.canonicalize().ok()?.parent()?.parent()?.to_owned();
    sdk_root.join(CBTEMULATOR).exists().then_some(sdk_root)
}

fn sdk_root_from_gcloud() -> PathBuf {
    let output = Command::new("gcloud")
        .args(["info", "--format=value(installation.sdk_root)"])
        .output()
        .expect("gcloud not found on PATH — install the Google Cloud SDK to run these tests");
    assert!(output.status.success(), "failed to query gcloud sdk root");

    let sdk_root = String::from_utf8(output.stdout)
        .expect("non-utf8 gcloud sdk root")
        .trim()
        .to_string();
    PathBuf::from(sdk_root)
}

pub fn require_bigtable_emulator() {
    cbtemulator_path();
    assert!(
        Command::new("cbt").arg("-version").output().is_ok(),
        "cbt not found on PATH — run: gcloud components install cbt"
    );
}

/// Create all required BigTable tables in parallel using async subprocesses.
pub async fn create_tables(host: &str, instance_id: &str) -> Result<()> {
    try_join_all(TABLES.iter().map(|table| {
        let host = host.to_string();
        let instance_id = instance_id.to_string();
        let table = *table;
        async move {
            let output = TokioCommand::new("cbt")
                .args(CBT_EMULATOR_ARGS)
                .args(["-instance", &instance_id, "-project", "emulator"])
                .arg("createtable")
                .arg(table)
                .env("BIGTABLE_EMULATOR_HOST", &host)
                .output()
                .await
                .with_context(|| format!("Failed to run cbt createtable {table}"))?;
            if !output.status.success() {
                bail!(
                    "cbt createtable {table} failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }

            let output = TokioCommand::new("cbt")
                .args(CBT_EMULATOR_ARGS)
                .args(["-instance", &instance_id, "-project", "emulator"])
                .args(["createfamily", table, "sui"])
                .env("BIGTABLE_EMULATOR_HOST", &host)
                .output()
                .await
                .with_context(|| format!("Failed to run cbt createfamily {table}"))?;
            if !output.status.success() {
                bail!(
                    "cbt createfamily {table} failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }

            Ok(())
        }
    }))
    .await?;
    Ok(())
}

/// Deterministic in-memory mock BigTable server for cross-crate read/write
/// path tests. Gated behind the `testing` feature so it never enters normal
/// builds. See [`crate::bigtable::mock_server`].
#[cfg(any(test, feature = "testing"))]
pub use crate::bigtable::mock_server::{MockBigtableServer, ReadRowsCall, ReadRowsResponseOrder};

/// Checkpoints 0 and 1 from [`TestCheckpointBuilder`], with a distinct user signature added
/// to each transaction, in the contents and in the transaction alike, and each summary's
/// `content_digest` updated to match. The builder signs no transaction, so without this a
/// reader that dropped or misplaced signatures would still rebuild matching contents.
/// Checkpoint 0 has two transactions and checkpoint 1 has one.
///
/// [`TestCheckpointBuilder`]: sui_types::test_checkpoint_data_builder::TestCheckpointBuilder
#[cfg(any(test, feature = "testing"))]
pub fn checkpoints_with_user_signatures() -> [Checkpoint; 2] {
    use sui_types::crypto::{AccountKeyPair, Signature, get_key_pair};
    use sui_types::messages_checkpoint::{CertifiedCheckpointSummary, CheckpointContents};
    use sui_types::signature::GenericSignature;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    let (_, keypair) = get_key_pair::<AccountKeyPair>();
    let mut builder = TestCheckpointBuilder::new(0)
        .start_transaction(0)
        .create_owned_object(10)
        .finish_transaction()
        .start_transaction(1)
        .create_owned_object(11)
        .finish_transaction();
    let first = builder.build_checkpoint();
    let second = builder
        .start_transaction(0)
        .create_owned_object(12)
        .finish_transaction()
        .build_checkpoint();
    [first, second].map(|mut checkpoint| {
        let sequence_number = checkpoint.summary.sequence_number as u8;
        for (index, transaction) in checkpoint.transactions.iter_mut().enumerate() {
            transaction.signatures = vec![GenericSignature::Signature(Signature::new_hashed(
                &[sequence_number, index as u8],
                &keypair,
            ))];
        }
        checkpoint.contents = CheckpointContents::new_with_digests_and_signatures(
            checkpoint.contents.iter().copied(),
            checkpoint
                .transactions
                .iter()
                .map(|transaction| transaction.signatures.clone())
                .collect(),
        );
        let mut summary = checkpoint.summary.data().clone();
        summary.content_digest = *checkpoint.contents.digest();
        checkpoint.summary = CertifiedCheckpointSummary::new_from_data_and_sig(
            summary,
            checkpoint.summary.auth_sig().clone(),
        );
        checkpoint
    })
}

/// Inserts checkpoint, transaction-sequence, transaction, and object rows into mock BigTable,
/// with the `checkpoints` columns the indexer writes.
#[cfg(any(test, feature = "testing"))]
pub async fn insert_checkpoint_rows(mock: &MockBigtableServer, checkpoint: &Checkpoint) {
    insert_checkpoint_rows_with(mock, checkpoint, ContentsColumns::OnlyCs).await
}

/// Which contents columns a `checkpoints` row has. Rows written by indexer versions that predate
/// `cs` have only `c`, and rows written by some later versions have both.
#[cfg(any(test, feature = "testing"))]
#[derive(Clone, Copy, Debug)]
pub enum ContentsColumns {
    OnlyC,
    OnlyCs,
    Both,
}

/// [`insert_checkpoint_rows`], with the contents columns `contents_columns` in the
/// `checkpoints` row.
#[cfg(any(test, feature = "testing"))]
pub async fn insert_checkpoint_rows_with(
    mock: &MockBigtableServer,
    checkpoint: &Checkpoint,
    contents_columns: ContentsColumns,
) {
    use crate::tables::{checkpoints, objects, transactions, tx_seq_digest};
    use sui_types::balance_change::derive_balance_changes_2;
    use sui_types::storage::ObjectKey;
    let summary = checkpoint.summary.data();
    let checkpoint_number = summary.sequence_number;
    let mut row: Vec<_> =
        checkpoints::encode(summary, checkpoint.summary.auth_sig(), &checkpoint.contents)
            .expect("encode checkpoint")
            .into_iter()
            .filter(|(column, _)| {
                !matches!(contents_columns, ContentsColumns::OnlyC)
                    || *column != checkpoints::col::CONTENTS_WITHOUT_SIGNATURES
            })
            .collect();
    if !matches!(contents_columns, ContentsColumns::OnlyCs) {
        let contents = bcs::to_bytes(&checkpoint.contents).expect("encode checkpoint contents");
        row.push((checkpoints::col::CONTENTS, contents.into()));
    }
    let key = checkpoints::encode_key(checkpoint_number);
    mock.insert_row(checkpoints::NAME, key, row).await;
    for object in checkpoint.object_set.iter() {
        let key = objects::encode_key(&ObjectKey(object.id(), object.version()));
        let row = objects::encode(object).expect("encode object");
        mock.insert_row(objects::NAME, key, row).await;
    }
    let first_transaction_sequence = summary
        .network_total_transactions
        .checked_sub(checkpoint.transactions.len() as u64)
        .expect("checkpoint transaction range");
    for (offset, transaction) in checkpoint.transactions.iter().enumerate() {
        let transaction_sequence = first_transaction_sequence + offset as u64;
        let digest = transaction.transaction.digest();
        let events = transaction.events.as_ref();
        let event_count = events.map_or(0, |events| events.data.len() as u32);
        let row = tx_seq_digest::encode(&digest, event_count, offset as u32, checkpoint_number);
        let key = tx_seq_digest::encode_key(transaction_sequence);
        mock.insert_row(tx_seq_digest::NAME, key, row).await;
        let balance_changes =
            derive_balance_changes_2(&transaction.effects, &checkpoint.object_set);
        let row = transactions::encode(
            &transaction.transaction,
            &transaction.signatures,
            &transaction.effects,
            &transaction.events,
            checkpoint_number,
            summary.timestamp_ms,
            &balance_changes,
            &transaction.unchanged_loaded_runtime_objects,
        )
        .expect("encode transaction");
        mock.insert_row(transactions::NAME, transactions::encode_key(&digest), row)
            .await;
    }
}
