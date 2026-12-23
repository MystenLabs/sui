// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

use bytes::{BufMut, Bytes};

use super::directory::Locator;
use super::{Row, record_len};
use crate::bigtable::client::cache::Stats;

const MAGIC: &[u8; 4] = b"SUI1";

/// The process-local checksum seed and absolute position bind the bytes to
/// this file incarnation and reservation. Padding is covered too.
pub(super) fn encode(
    buffer: &mut Vec<u8>,
    checksum: &RandomState,
    locator: Locator,
    namespace: &[u8],
    row: &Row,
) {
    let start = buffer.len();
    debug_assert_eq!(locator.len(), record_len(namespace, row));
    buffer.reserve(locator.len());
    buffer.extend_from_slice(MAGIC);
    buffer.put_u64_le(locator.position());
    buffer.put_i64_le(row.timestamp);
    buffer.put_u32_le(namespace.len() as u32);
    buffer.put_u32_le(row.key.len() as u32);
    buffer.put_u32_le(row.cells.len() as u32);
    buffer.extend_from_slice(namespace);
    buffer.extend_from_slice(&row.key);
    for (qualifier, value) in &row.cells {
        buffer.put_u32_le(qualifier.len() as u32);
        buffer.put_u32_le(value.len() as u32);
        buffer.extend_from_slice(qualifier);
        buffer.extend_from_slice(value);
    }
    buffer.resize(start + locator.len() - 8, 0);
    let digest = checksum.hash_one(&buffer[start..]);
    buffer.put_u64_le(digest);
}

fn take<const N: usize>(data: &mut &[u8]) -> Option<[u8; N]> {
    data.split_off(..N)?.try_into().ok()
}

fn length(data: &mut &[u8]) -> Option<usize> {
    Some(u32::from_le_bytes(take(data)?) as usize)
}

pub(super) fn decode(
    buffer: &[u8],
    checksum: &RandomState,
    locator: Locator,
    namespace: &[u8],
    key: &[u8],
    stats: &Stats,
) -> Option<Arc<Row>> {
    if buffer.len() != locator.len() {
        return None;
    }
    let (mut data, digest) = buffer.split_last_chunk()?;
    if checksum.hash_one(data) != u64::from_le_bytes(*digest)
        || data.split_off(..MAGIC.len())? != MAGIC
        || u64::from_le_bytes(take(&mut data)?) != locator.position()
    {
        return None;
    }
    let timestamp = i64::from_le_bytes(take(&mut data)?);
    let namespace_len = length(&mut data)?;
    let key_len = length(&mut data)?;
    let count = length(&mut data)?;
    if data.split_off(..namespace_len)? != namespace
        || data.split_off(..key_len)? != key
        || count == 0
        || count > data.len() / 8
    {
        return None;
    }
    let mut cells = Vec::with_capacity(count);
    let mut payload = key.len();
    for _ in 0..count {
        let q = length(&mut data)?;
        let v = length(&mut data)?;
        let qualifier = data.split_off(..q)?;
        let value = data.split_off(..v)?;
        cells.push((
            Bytes::copy_from_slice(qualifier),
            Bytes::copy_from_slice(value),
        ));
        payload += q + v;
    }
    let weight = Row::row_weight(payload, cells.capacity(), 0);
    let row = Row::from_detached(
        (Bytes::copy_from_slice(key), cells, timestamp),
        stats,
        Default::default(),
        weight,
    );
    (record_len(namespace, &row) == locator.len()).then_some(row)
}
