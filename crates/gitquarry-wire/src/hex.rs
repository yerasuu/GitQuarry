//! Lowercase hex, two digits per byte: how digests and random secrets are
//! written wherever they are stored or compared as text, so the form must not
//! change.

use std::fmt::Write;

pub fn encode(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}
