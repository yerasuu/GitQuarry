//! Nothing is written to a remote while the repo is archived or deleted: no
//! push, no deletion, no release and no merge request, whoever asks and however
//! long ago the run started. A run that starts on such a repo waits for it to
//! be unarchived or restored; one under way asks again, past the read cache,
//! right before each write, and stops at the first one refused. Nothing it left
//! undone is recorded as a failure of a ref, a release or a merge request, so
//! the first run afterwards carries on from there.
//!
//! The question is asked by uid, so another repo that took the name of a purged
//! one answers nothing for it.
//!
//! What is left is the window between that question and the write itself: a
//! write already on its way when the repo is archived or deleted still lands.

use crate::notice::SyncNotice;
use anyhow::Result;
use gitquarry_core::app::ResolvedRepo;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_forge_clients::{
    Conditional, DeleteOutcome, DownloadedAsset, ForgeApi, MrPatch, NewRemoteMr, ReleaseApi, ReleaseCaps,
    ReleaseFields, RemoteAsset, RemoteComment, RemoteMr, RemoteRelease,
};
use gitquarry_wire::without_contents;
use std::path::Path;
use tokio::io::AsyncRead;

/// Why nothing may be written to a remote now.
#[derive(Debug, PartialEq)]
pub(crate) enum WritesRefused {
    Archived,
    /// Soft-deleted, a purge under way included.
    Deleted,
    /// The repo's config couldn't be read, for this reason, so nothing says
    /// that it may. A purged repo has none.
    Unread(String),
}

impl WritesRefused {
    /// The refusal `e` ended on, `None` if it failed on anything else. Looks
    /// through the context added around it.
    pub(crate) fn of(e: &anyhow::Error) -> Option<&Self> {
        e.chain().find_map(|cause| cause.downcast_ref())
    }

    /// What `config` refuses. Deleted comes first: unarchiving wouldn't help.
    pub(crate) fn by(config: &RepoConfig) -> Option<Self> {
        if config.deleted_at.is_some() {
            Some(Self::Deleted)
        } else if config.archived {
            Some(Self::Archived)
        } else {
            None
        }
    }

    /// What a mirror whose sync waits because of this says.
    pub(crate) fn outcome(&self) -> (String, Option<SyncNotice>) {
        match self {
            Self::Archived => (
                "the repo is archived: the mirror isn't synced until it is unarchived".to_string(),
                Some(SyncNotice::Archived),
            ),
            Self::Deleted => (
                "the repo is deleted: the mirror isn't synced until it is restored".to_string(),
                Some(SyncNotice::Deleted),
            ),
            Self::Unread(_) => (self.to_string(), None),
        }
    }
}

impl std::fmt::Display for WritesRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Archived => f.write_str("the repo is archived and read-only: unarchive it first"),
            Self::Deleted => f.write_str("the repo is deleted: restore it first"),
            Self::Unread(error) => write!(
                f,
                "couldn't read whether the repo is archived or deleted, so nothing is written to the remote: {error}"
            ),
        }
    }
}

impl std::error::Error for WritesRefused {}

/// Whether a remote of `resolved` may be written to now, asked past the read
/// cache: another process may have just archived or deleted it.
pub(crate) async fn allow_writes(resolved: &ResolvedRepo) -> Result<(), WritesRefused> {
    match resolved.remote.get_repo_config_uncached().await {
        Ok(config) => WritesRefused::by(&config).map_or(Ok(()), Err),
        Err(e) => Err(WritesRefused::Unread(without_contents(&e))),
    }
}

/// A forge's client whose writes fail with [`WritesRefused`], nothing sent,
/// while the repo is archived or deleted. Reads always go through.
pub(crate) struct WhileWritable<'a, A> {
    pub(crate) resolved: &'a ResolvedRepo,
    pub(crate) api: A,
}

#[async_trait::async_trait]
impl ForgeApi for WhileWritable<'_, Box<dyn ForgeApi>> {
    async fn list_merge_requests(&self, since: Option<&str>) -> Result<Vec<RemoteMr>> {
        self.api.list_merge_requests(since).await
    }

    async fn get_merge_request(&self, number: u64) -> Result<Option<RemoteMr>> {
        self.api.get_merge_request(number).await
    }

    async fn create_merge_request(&self, new: NewRemoteMr) -> Result<RemoteMr> {
        allow_writes(self.resolved).await?;
        self.api.create_merge_request(new).await
    }

    async fn update_merge_request(&self, number: u64, patch: MrPatch) -> Result<()> {
        allow_writes(self.resolved).await?;
        self.api.update_merge_request(number, patch).await
    }

    async fn accept_merge_request(&self, number: u64) -> Result<RemoteMr> {
        allow_writes(self.resolved).await?;
        self.api.accept_merge_request(number).await
    }

    async fn list_comments(&self, number: u64) -> Result<Vec<RemoteComment>> {
        self.api.list_comments(number).await
    }

    async fn add_comment(&self, number: u64, body: &str) -> Result<RemoteComment> {
        allow_writes(self.resolved).await?;
        self.api.add_comment(number, body).await
    }
}

#[async_trait::async_trait]
impl ReleaseApi for WhileWritable<'_, Box<dyn ReleaseApi>> {
    async fn list_releases(&self, etag: Option<&str>) -> Result<Conditional<Vec<RemoteRelease>>> {
        self.api.list_releases(etag).await
    }

    async fn get_release_by_tag(&self, tag: &str) -> Result<Option<RemoteRelease>> {
        self.api.get_release_by_tag(tag).await
    }

    async fn get_release(&self, id: u64) -> Result<Option<RemoteRelease>> {
        self.api.get_release(id).await
    }

    async fn create_release(&self, tag: &str, fields: &ReleaseFields) -> Result<RemoteRelease> {
        allow_writes(self.resolved).await?;
        self.api.create_release(tag, fields).await
    }

    async fn update_release(&self, id: u64, fields: &ReleaseFields) -> Result<RemoteRelease> {
        allow_writes(self.resolved).await?;
        self.api.update_release(id, fields).await
    }

    async fn delete_release(&self, id: u64) -> Result<DeleteOutcome> {
        allow_writes(self.resolved).await?;
        self.api.delete_release(id).await
    }

    async fn upload_asset(
        &self,
        release_id: u64,
        name: &str,
        source: Box<dyn AsyncRead + Send + Unpin>,
        size: u64,
    ) -> Result<RemoteAsset> {
        allow_writes(self.resolved).await?;
        self.api.upload_asset(release_id, name, source, size).await
    }

    async fn download_asset(&self, asset: &RemoteAsset, scratch: &Path) -> Result<DownloadedAsset> {
        self.api.download_asset(asset, scratch).await
    }

    async fn delete_asset(&self, asset_id: u64) -> Result<DeleteOutcome> {
        allow_writes(self.resolved).await?;
        self.api.delete_asset(asset_id).await
    }

    fn capabilities(&self) -> ReleaseCaps {
        self.api.capabilities()
    }
}
