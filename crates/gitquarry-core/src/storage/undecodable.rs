//! Telling a damaged record from a bucket or a key that can't be trusted.

/// What a scan does with a record [`is_undecodable`] is about.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Undecodable {
    /// For anything that decides a write on what the scan returns.
    Fail,
    /// Count it and go on, for a listing shown to someone.
    Skip,
}

/// Whether a read failed only because the object, already fetched and
/// decrypted, doesn't hold the record expected there. False for a storage
/// error and for a failed decrypt, which `s3db` reports before it ever
/// parses.
pub(crate) fn is_undecodable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<rmp_serde::decode::Error>())
}
