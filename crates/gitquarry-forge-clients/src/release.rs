//! `ReleaseApi`: the release half of a forge, kept apart from
//! [`crate::ForgeApi`] because the release sync runs only in the periodic
//! sweep and "sync now", never in the MR sync's path
//! (`docs/external-mirror-concept.md` §9).

use crate::Conditional;
use anyhow::Result;
use sha2::{Digest, Sha256};

/// A release as the forge returned it. Built only from a response body,
/// never from what was sent, so a field the forge rewrote or dropped
/// shows up in the next digest comparison instead of being assumed.
#[derive(Debug, Clone)]
pub struct RemoteRelease {
    /// Forge-native id; what [`ReleaseApi::update_release`] and
    /// [`ReleaseApi::delete_release`] take.
    pub id: u64,
    pub tag: String,
    pub fields: ReleaseFields,
    pub created_at: String,
    /// `None` while the release is a draft.
    pub published_at: Option<String>,
    pub assets: Vec<RemoteAsset>,
}

/// What a release sync copies between sides and compares by
/// [`Self::digest`]. A forge that answers `null` for a title or notes
/// maps it to `""`, so an unset and an empty field digest the same.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseFields {
    pub title: String,
    pub notes: String,
    pub draft: bool,
    pub prerelease: bool,
}

impl ReleaseFields {
    /// Lower-case sha256 hex over a length-prefixed encoding of every
    /// field, stable across processes and versions of this crate: it is
    /// stored in the release link and compared against a later sync's.
    /// The length prefix keeps `("ab", "c")` and `("a", "bc")` apart.
    pub fn digest(&self) -> String {
        let mut hasher = Sha256::new();
        for text in [&self.title, &self.notes] {
            hasher.update((text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
        }
        hasher.update([u8::from(self.draft), u8::from(self.prerelease)]);
        let digest: [u8; 32] = hasher.finalize().into();
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for byte in digest {
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        out
    }
}

/// One file attached to a release, as the forge lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAsset {
    pub id: u64,
    pub name: String,
    pub size: u64,
    /// Lower-case hex, only when the forge reports a sha256 digest; older
    /// assets and forges without digests leave it `None`.
    pub sha256: Option<String>,
    /// The forge's upload state (`uploaded`, or `starter` after an upload
    /// that failed half way), verbatim.
    pub state: String,
}

/// How a release deletion ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    /// Already absent: someone else deleted it, which is the end state the
    /// caller wanted.
    Gone,
    /// The forge refuses to delete it (an immutable release on GitHub). A
    /// permanent state, not something to retry.
    Immutable,
}

/// What a forge's releases can carry, so a sync skips a field the other
/// side cannot hold instead of reading its absence as a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseCaps {
    pub drafts: bool,
    pub prerelease: bool,
    pub binary_assets: bool,
}

/// One forge's release endpoints, reduced to what the release sync needs.
/// `Send + Sync` for the same reason as [`crate::ForgeApi`].
#[async_trait::async_trait]
pub trait ReleaseApi: Send + Sync {
    /// Every release, newest first, drafts included when the token can see
    /// them.
    ///
    /// `etag` is one an earlier call returned. An ETag is only offered,
    /// and a 304 only honoured, when the whole list fit in one page: a
    /// multi-page list always comes back `Fresh` with `etag: None`,
    /// because one page's ETag says nothing about the others.
    ///
    /// # Errors
    ///
    /// Any failed page, a pagination link off the forge's API, or a list
    /// longer than the page cap: a truncated list would read as remote
    /// deletions downstream, so it is an error rather than a partial `Ok`.
    async fn list_releases(&self, etag: Option<&str>) -> Result<Conditional<Vec<RemoteRelease>>>;

    /// The published release for `tag`, `None` if there is none. Drafts
    /// are never returned here (GitHub does not resolve a draft by tag);
    /// a caller looking for one goes through [`Self::list_releases`].
    async fn get_release_by_tag(&self, tag: &str) -> Result<Option<RemoteRelease>>;

    /// Creates a release for a tag that already exists on the forge.
    ///
    /// # Errors
    ///
    /// Refused before anything is written if the forge does not have the
    /// tag: creating it from the default branch would publish a tag that
    /// points somewhere the local one does not.
    async fn create_release(&self, tag: &str, fields: &ReleaseFields) -> Result<RemoteRelease>;

    async fn update_release(&self, id: u64, fields: &ReleaseFields) -> Result<RemoteRelease>;

    /// Deletes the release only; the tag stays.
    async fn delete_release(&self, id: u64) -> Result<DeleteOutcome>;

    fn capabilities(&self) -> ReleaseCaps;
}
