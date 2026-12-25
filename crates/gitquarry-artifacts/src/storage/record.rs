//! The size of an s3db record, known before it is written.
//!
//! s3db refuses a record whose MessagePack encoding is over
//! [`s3db::MAX_OBJECT_BYTES`], but only as it writes it. A version record is
//! written after its blobs are uploaded and charged, so a manifest found too
//! large there is a server fault with the client's bytes already stored;
//! measuring first lets a publish refuse it before it writes anything.
//!
//! s3db encodes with `rmp_serde::to_vec_named` and checks the length before
//! sealing. The length here is computed over the record's `serde_json::Value`
//! form, which holds a struct as a map of its field names just as
//! `to_vec_named` writes it, with the sizes of the
//! [MessagePack spec](https://github.com/msgpack/msgpack/blob/master/spec.md)
//! as rmp 0.8 writes them: integers in their smallest form, strings, arrays
//! and maps with the smallest length header, and every float as a 9-byte
//! float 64. If s3db changes its encoding this goes stale silently, which is
//! what the boundary test in `tests/registry/domain_package.rs` is there to catch.

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;

/// What sealing adds on top of the encoded record: a 24-byte nonce, the
/// 1-byte header and the 16-byte Poly1305 tag (`s3db_crypto::Cipher::seal`).
/// s3db's limit doesn't count it; the bucket stores it.
const SEAL_OVERHEAD_BYTES: u64 = 24 + 1 + 16;

/// The length of `value` as s3db encodes it, the figure its
/// [`s3db::MAX_OBJECT_BYTES`] limit applies to.
pub(crate) fn encoded_len<T: Serialize>(value: &T) -> Result<u64> {
    let value = serde_json::to_value(value).context("measuring a record before storing it")?;
    Ok(value_len(&value))
}

/// The length of `value` as the bucket stores it, sealed: what its owner's
/// quota is charged for it.
pub(crate) fn stored_len<T: Serialize>(value: &T) -> Result<u64> {
    Ok(encoded_len(value)? + SEAL_OVERHEAD_BYTES)
}

fn value_len(value: &Value) -> u64 {
    match value {
        Value::Null | Value::Bool(_) => 1,
        Value::Number(n) => match (n.as_u64(), n.as_i64()) {
            (Some(u), _) => uint_len(u),
            (None, Some(i)) => negative_int_len(i),
            (None, None) => 9,
        },
        Value::String(s) => str_len(s),
        Value::Array(items) => collection_header_len(items.len()) + items.iter().map(value_len).sum::<u64>(),
        Value::Object(map) => {
            collection_header_len(map.len()) + map.iter().map(|(k, v)| str_len(k) + value_len(v)).sum::<u64>()
        }
    }
}

fn uint_len(u: u64) -> u64 {
    match u {
        0..=0x7f => 1,
        0x80..=0xff => 2,
        0x100..=0xffff => 3,
        0x1_0000..=0xffff_ffff => 5,
        _ => 9,
    }
}

/// Only reached for negative values: serde_json holds every non-negative
/// integer as a `u64`.
fn negative_int_len(i: i64) -> u64 {
    match i {
        -32..=-1 => 1,
        -128..=-33 => 2,
        -32_768..=-129 => 3,
        -2_147_483_648..=-32_769 => 5,
        _ => 9,
    }
}

fn str_len(s: &str) -> u64 {
    let len = s.len() as u64;
    let header = match len {
        0..=31 => 1,
        32..=0xff => 2,
        0x100..=0xffff => 3,
        _ => 5,
    };
    header + len
}

fn collection_header_len(len: usize) -> u64 {
    match len {
        0..=15 => 1,
        16..=0xffff => 3,
        _ => 5,
    }
}
