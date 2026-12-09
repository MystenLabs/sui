// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Objects v2 table: every version of every object, live or removed, with each row's cells
//! timestamped by the checkpoint that wrote it.
//!
//! Row key: `object_id (32B) || (u64::MAX - version) (8B big-endian)`
//!
//! Rows hold the cells of [`super::objects`] rows: a live row holds the object, a tombstone the
//! removal's status and transaction. One pipeline writes both, so a deletion or wrap is present
//! wherever the pipeline has run. Every cell's timestamp is
//! [`super::checkpoint_cell_timestamp_ms`] of the checkpoint that wrote the row, so a
//! timestamp-range filter ending at checkpoint `C` hides every row written above `C` on the
//! server, and the timestamp of a row read back is the checkpoint that wrote it.
//!
//! An object's rows sort newest version first, so its newest row at or below version `V` is the
//! first row of a forward scan from `(object_id, V)` to `(object_id, 0)`. Its versions increase in
//! checkpoint order, so with the filter at checkpoint `C` that row is the object's newest version
//! at or below `V` written by the end of `C`. The scan reads the rows it skips, the versions at
//! or below `V` written above `C`, on the server.
//!
//! A version is written by one transaction, in one checkpoint, so every write of a row, including
//! a rewrite by another indexer or a re-run over the same checkpoints, carries the same cells at
//! the same timestamp and leaves the row as it was.

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use sui_types::base_types::{ObjectID, SequenceNumber};
use sui_types::storage::ObjectKey;

use crate::tables::checkpoint_of_cell_timestamp_micros;
use crate::tables::objects::ObjectVersionRow;
use crate::tables::objects::decode_version_row;

pub const NAME: &str = "objects_v2";

/// Length of a row key: an object id followed by an 8-byte inverted version.
const KEY_LENGTH: usize = ObjectID::LENGTH + 8;

/// A row of the objects v2 table, with the checkpoint that wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectsV2Row {
    /// The checkpoint that wrote the row, from its cell timestamp.
    pub checkpoint: u64,
    pub row: ObjectVersionRow,
}

pub fn encode_key(object_key: &ObjectKey) -> Vec<u8> {
    let mut key = Vec::with_capacity(KEY_LENGTH);
    key.extend_from_slice(object_key.0.as_ref());
    key.extend_from_slice(&(u64::MAX - object_key.1.value()).to_be_bytes());
    key
}

/// The `ObjectKey` of a row key built by [`encode_key`].
pub fn decode_key(row_key: &[u8]) -> Result<ObjectKey> {
    ensure!(
        row_key.len() == KEY_LENGTH,
        "objects_v2 row key has {} bytes, expected {KEY_LENGTH}",
        row_key.len(),
    );
    let (id, inverted) = row_key.split_at(ObjectID::LENGTH);
    let inverted = u64::from_be_bytes(inverted.try_into().expect("8-byte version suffix"));
    Ok(ObjectKey(
        ObjectID::from_bytes(id).context("objects_v2 row key has an invalid object id")?,
        SequenceNumber::from_u64(u64::MAX - inverted),
    ))
}

/// Parse a row whose newest cell has timestamp `timestamp_micros`, read with live objects'
/// contents if `with_contents` (see [`decode_version_row`]).
pub fn decode(
    row: &[(Bytes, Bytes)],
    timestamp_micros: i64,
    with_contents: bool,
) -> Result<ObjectsV2Row> {
    Ok(ObjectsV2Row {
        checkpoint: checkpoint_of_cell_timestamp_micros(timestamp_micros)?,
        row: decode_version_row(row, with_contents)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERSIONS: [u64; 7] = [0, 1, 255, 256, 1 << 32, u64::MAX - 1, u64::MAX];

    #[test]
    fn keys_round_trip() {
        let id = ObjectID::random();
        for version in VERSIONS {
            let key = ObjectKey(id, SequenceNumber::from_u64(version));
            let encoded = encode_key(&key);
            assert_eq!(encoded.len(), KEY_LENGTH);
            assert_eq!(decode_key(&encoded).unwrap(), key);
        }
        assert!(decode_key(&encode_key(&ObjectKey(id, SequenceNumber::MIN))[1..]).is_err());
    }

    /// An object's rows sort newest version first, and never interleave with another object's.
    #[test]
    fn keys_sort_versions_newest_first() {
        let id = ObjectID::from_single_byte(0x42);
        let key = |id, version| encode_key(&ObjectKey(id, SequenceNumber::from_u64(version)));
        for (i, a) in VERSIONS.iter().enumerate() {
            for b in &VERSIONS[i + 1..] {
                assert!(key(id, *a) > key(id, *b), "{a} < {b}");
            }
        }
        let before = ObjectID::from_single_byte(0x41);
        let after = ObjectID::from_single_byte(0x43);
        assert!(key(before, 0) < key(id, u64::MAX));
        assert!(key(id, 0) < key(after, u64::MAX));
    }
}
