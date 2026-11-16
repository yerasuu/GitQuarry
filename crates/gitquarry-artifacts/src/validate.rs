//! Checks on every caller-supplied identifier that ends up in an S3 key, a
//! collection prefix or a served filename, applied before any of them is
//! formed. `s3db::Collection::new_owned` takes its prefix as given, so a
//! `/`, a `..` or a `%` in a format or package name would address another
//! package's (or another format's) collections.
//!
//! Errors name the field and the rule, never the value: the value is
//! untrusted and can be arbitrarily long or carry control bytes.

use anyhow::{Result, bail};

/// npm's own ceiling for a package name, scope included
/// ([npm: package.json `name`](https://docs.npmjs.com/cli/v10/configuring-npm/package-json#name)).
const MAX_NAME_LEN: usize = 214;
const MAX_VERSION_LEN: usize = 128;
const MAX_FILENAME_LEN: usize = 255;
const SHA256_HEX_LEN: usize = 64;
const OWNER_UID_LEN: usize = 32;

/// `artifacts/pkg/<format>/meta` and `artifacts/pkg/<format>/tags` sit next
/// to every `artifacts/pkg/<format>/<name>/versions`, so a package named
/// after either would put its versions inside that collection and
/// `list_packages` would read them back as packages.
const RESERVED_NAMES: [&str; 2] = ["meta", "tags"];

pub(crate) fn validate_format(format: &str) -> Result<()> {
    match format {
        "raw" | "npm" => Ok(()),
        _ => bail!("invalid package format (expected \"raw\" or \"npm\")"),
    }
}

/// Unscoped names are one segment; npm names may also be `@scope/name`,
/// the only shape in which a `/` is accepted. npm names are lowercase, as
/// npm itself requires for new packages.
pub(crate) fn validate_package_name(format: &str, name: &str) -> Result<()> {
    validate_format(format)?;
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        bail!("invalid package name (expected 1 to {MAX_NAME_LEN} bytes)");
    }
    let lowercase_only = format == "npm";
    let bare = match name.strip_prefix('@') {
        Some(scoped) if format == "npm" => {
            let Some((scope, bare)) = scoped.split_once('/') else {
                bail!("invalid package name (a scoped name is \"@scope/name\")");
            };
            if !is_name_segment(scope, lowercase_only) {
                bail!("invalid package scope (expected [a-z0-9._-], starting with a letter or digit)");
            }
            bare
        }
        _ => name,
    };
    if !is_name_segment(bare, lowercase_only) {
        bail!("invalid package name (expected [A-Za-z0-9._-], starting with a letter or digit; [a-z] only for npm)");
    }
    if RESERVED_NAMES.contains(&name) {
        bail!("invalid package name (\"meta\" and \"tags\" are reserved)");
    }
    Ok(())
}

/// Wide enough for semver with pre-release and build metadata (`1.0.0-rc.1+build.5`).
pub(crate) fn validate_version(version: &str) -> Result<()> {
    if version.is_empty() || version.len() > MAX_VERSION_LEN {
        bail!("invalid version (expected 1 to {MAX_VERSION_LEN} bytes)");
    }
    if !starts_alphanumeric(version) || !version.bytes().all(|b| is_word_byte(b) || b == b'+') {
        bail!("invalid version (expected [A-Za-z0-9.+_-], starting with a letter or digit)");
    }
    Ok(())
}

/// A filename is a single path component: it is handed back to clients as
/// the name to save the download under.
pub(crate) fn validate_filename(filename: &str) -> Result<()> {
    if filename.is_empty() || filename.len() > MAX_FILENAME_LEN {
        bail!("invalid filename (expected 1 to {MAX_FILENAME_LEN} bytes)");
    }
    if !starts_alphanumeric(filename) || !filename.bytes().all(|b| is_word_byte(b) || b == b'+') {
        bail!("invalid filename (expected [A-Za-z0-9.+_-], starting with a letter or digit)");
    }
    Ok(())
}

/// Exactly the shape `blob::upload_blob` produces, since a blob's key is
/// compared byte for byte with the hash of its content: an uppercase or
/// truncated value names no blob that could ever verify.
pub(crate) fn validate_sha256(sha256_hex: &str) -> Result<()> {
    if sha256_hex.len() != SHA256_HEX_LEN || !sha256_hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        bail!("invalid sha256 (expected {SHA256_HEX_LEN} lowercase hex digits)");
    }
    Ok(())
}

/// The shape `gitquarry_wire::Uid::new` mints. `Uid` itself takes any
/// string, and an owner's uid becomes part of its quota records' keys.
pub(crate) fn validate_owner_uid(uid: &str) -> Result<()> {
    if uid.len() != OWNER_UID_LEN || !uid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        bail!("invalid owner uid (expected {OWNER_UID_LEN} lowercase hex digits)");
    }
    Ok(())
}

fn is_name_segment(segment: &str, lowercase_only: bool) -> bool {
    starts_alphanumeric(segment)
        && segment
            .bytes()
            .all(|b| is_word_byte(b) && !(lowercase_only && b.is_ascii_uppercase()))
}

fn starts_alphanumeric(raw: &str) -> bool {
    raw.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}
