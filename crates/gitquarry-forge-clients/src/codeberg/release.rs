//! [`ReleaseApi`] over Gitea/Forgejo's `/repos/{owner}/{repo}/releases`
//! endpoints. Asset transfers live in [`super::assets`]; here assets are
//! only read back as part of a release.

use super::{Attachment, CodebergForge, MAX_PAGES, PER_PAGE};
use crate::http::read_json;
use crate::{
    Conditional, DeleteOutcome, DownloadedAsset, ForgeError, ReleaseApi, ReleaseCaps, ReleaseFields, RemoteAsset,
    RemoteRelease,
};
use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokio::io::AsyncRead;

/// What [`RemoteAsset::state`] says of every Gitea attachment: it has no
/// half-uploaded state, an attachment either exists or does not.
pub(super) const UPLOADED: &str = "uploaded";

impl CodebergForge {
    /// `<api_base>/repos/<owner>/<repo>/<segments...>`, each segment
    /// percent-encoded on its own: a tag may hold `?` or `#`, and splicing
    /// it into a string would address a different endpoint.
    pub(super) fn repo_api_url(&self, segments: &[&str]) -> Result<Url> {
        let mut url = Url::parse(&self.api_base).with_context(|| format!("Gitea API base {}", self.api_base))?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("Gitea API base {} cannot take a path", self.api_base))?
            .pop_if_empty()
            .extend(["repos", self.owner.as_str(), self.repo.as_str()])
            .extend(segments);
        Ok(url)
    }

    /// The next page's URL, refused unless it stays on this forge's API.
    /// The `Link` header is the server's choice, and following it blindly
    /// would let a forge point this server's token at another host. The URL
    /// is parsed so `..` segments are resolved before the path is compared.
    fn checked_next(&self, next: Option<String>) -> Result<Option<String>> {
        let Some(url) = next else { return Ok(None) };
        let stays = Url::parse(&url)
            .ok()
            .zip(Url::parse(&self.api_base).ok())
            .is_some_and(|(link, base)| {
                link.origin() == base.origin()
                    && link
                        .path()
                        .starts_with(&format!("{}/", base.path().trim_end_matches('/')))
            });
        if !stays {
            bail!("Gitea pagination link leaves {}: {url}", self.api_base);
        }
        Ok(Some(url))
    }

    async fn get_page<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<(T, Option<String>)> {
        let resp = self.http.send(self.request(Method::GET, url)).await?;
        let next = crate::next_link(resp.headers());
        Ok((read_json(resp, url).await?, self.checked_next(next)?))
    }

    /// Whether `tag` exists on the forge. Asked before a create because
    /// Gitea, given a tag it does not have, creates it from the default
    /// branch rather than refusing.
    async fn tag_exists(&self, tag: &str) -> Result<bool> {
        let url = self.repo_api_url(&["tags", tag])?;
        match self.http.send(self.request(Method::GET, url.as_str())).await {
            Ok(_) => Ok(true),
            Err(ForgeError::Status { status: 404, .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Maps a release and remembers where its attachments live.
    fn release_from(&self, release: GtRelease) -> RemoteRelease {
        let draft = release.draft;
        let mut known = self
            .attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for asset in release.assets.iter().flatten() {
            known.insert(
                asset.id,
                Attachment {
                    release_id: release.id,
                    uuid: asset.uuid.clone(),
                },
            );
        }
        drop(known);
        RemoteRelease {
            id: release.id,
            tag: release.tag_name,
            fields: ReleaseFields {
                title: release.name.unwrap_or_default(),
                notes: release.body.unwrap_or_default(),
                draft,
                prerelease: release.prerelease,
            },
            created_at: release.created_at,
            // Gitea fills `published_at` from the creation time even for a
            // draft, which has not been published.
            published_at: release.published_at.filter(|_| !draft),
            updated_at: None,
            assets: release.assets.into_iter().flatten().map(RemoteAsset::from).collect(),
            links: 0,
        }
    }
}

/// `url` drops a `.` or `..` segment instead of encoding it, which would
/// silently turn a per-tag URL into its parent's. Git refuses both as a
/// tag name, so neither can name a real release.
fn check_tag(tag: &str) -> Result<()> {
    if tag.is_empty() || tag == "." || tag == ".." {
        bail!("invalid tag name {tag:?}");
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct GtRelease {
    id: u64,
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Option<Vec<GtAsset>>,
}

/// Gitea reports no digest for an attachment, so the sync computes the
/// sha256 itself.
#[derive(Debug, Deserialize)]
pub(super) struct GtAsset {
    pub(super) id: u64,
    name: String,
    size: u64,
    #[serde(default)]
    pub(super) uuid: String,
}

impl From<GtAsset> for RemoteAsset {
    fn from(a: GtAsset) -> Self {
        RemoteAsset {
            id: a.id,
            name: a.name,
            size: a.size,
            sha256: None,
            state: UPLOADED.to_string(),
        }
    }
}

/// `target_commitish` is never sent: the tag exists already, and omitting
/// it keeps Gitea from moving or creating one.
#[derive(Debug, Serialize)]
struct GtNewRelease<'a> {
    tag_name: &'a str,
    name: &'a str,
    body: &'a str,
    draft: bool,
    prerelease: bool,
}

#[derive(Debug, Serialize)]
struct GtEditRelease<'a> {
    name: &'a str,
    body: &'a str,
    draft: bool,
    prerelease: bool,
}

#[async_trait::async_trait]
impl ReleaseApi for CodebergForge {
    async fn list_releases(&self, etag: Option<&str>) -> Result<Conditional<Vec<RemoteRelease>>> {
        let mut url = self.repo_api_url(&["releases"])?;
        url.query_pairs_mut().append_pair("limit", &PER_PAGE.to_string());
        let url = url.to_string();
        let (resp, etag) = match self
            .http
            .send_conditional(self.request(Method::GET, &url), etag)
            .await?
        {
            Conditional::NotModified => return Ok(Conditional::NotModified),
            Conditional::Fresh { value, etag } => (value, etag),
        };
        let mut next = self.checked_next(crate::next_link(resp.headers()))?;
        let mut out: Vec<RemoteRelease> = read_json::<Vec<GtRelease>>(resp, &url)
            .await?
            .into_iter()
            .map(|r| self.release_from(r))
            .collect();
        if next.is_none() {
            return Ok(Conditional::Fresh { value: out, etag });
        }
        let mut pages = 1;
        while let Some(page) = next {
            if pages == MAX_PAGES {
                bail!(
                    "Gitea release list of {}/{} runs past {MAX_PAGES} pages",
                    self.owner,
                    self.repo
                );
            }
            let (releases, link): (Vec<GtRelease>, _) = self.get_page(&page).await?;
            out.extend(releases.into_iter().map(|r| self.release_from(r)));
            next = link;
            pages += 1;
        }
        Ok(Conditional::Fresh { value: out, etag: None })
    }

    async fn get_release_by_tag(&self, tag: &str) -> Result<Option<RemoteRelease>> {
        check_tag(tag)?;
        let url = self.repo_api_url(&["releases", "tags", tag])?.to_string();
        let resp = match self.http.send(self.request(Method::GET, &url)).await {
            Ok(resp) => resp,
            Err(ForgeError::Status { status: 404, .. }) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let release = self.release_from(read_json::<GtRelease>(resp, &url).await?);
        // A draft's tag can resolve here; callers rely on this call never
        // returning one.
        Ok(Some(release).filter(|r| !r.fields.draft))
    }

    async fn get_release(&self, id: u64) -> Result<Option<RemoteRelease>> {
        let url = self.repo_api_url(&["releases", &id.to_string()])?.to_string();
        match self.http.send(self.request(Method::GET, &url)).await {
            Ok(resp) => Ok(Some(self.release_from(read_json::<GtRelease>(resp, &url).await?))),
            Err(ForgeError::Status { status: 404, .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn create_release(&self, tag: &str, fields: &ReleaseFields) -> Result<RemoteRelease> {
        check_tag(tag)?;
        if !self.tag_exists(tag).await? {
            bail!(
                "tag {tag:?} does not exist on {}/{}; push it before creating its release",
                self.owner,
                self.repo
            );
        }
        let url = self.repo_api_url(&["releases"])?.to_string();
        let req = self.request(Method::POST, &url).json(&GtNewRelease {
            tag_name: tag,
            name: &fields.title,
            body: &fields.notes,
            draft: fields.draft,
            prerelease: fields.prerelease,
        });
        let resp = self.http.send(req).await?;
        Ok(self.release_from(read_json::<GtRelease>(resp, &url).await?))
    }

    async fn update_release(&self, id: u64, fields: &ReleaseFields) -> Result<RemoteRelease> {
        let url = self.repo_api_url(&["releases", &id.to_string()])?.to_string();
        let req = self.request(Method::PATCH, &url).json(&GtEditRelease {
            name: &fields.title,
            body: &fields.notes,
            draft: fields.draft,
            prerelease: fields.prerelease,
        });
        let resp = self.http.send(req).await?;
        Ok(self.release_from(read_json::<GtRelease>(resp, &url).await?))
    }

    async fn delete_release(&self, id: u64) -> Result<DeleteOutcome> {
        let url = self.repo_api_url(&["releases", &id.to_string()])?.to_string();
        match self.http.send(self.request(Method::DELETE, &url)).await {
            Ok(_) => Ok(DeleteOutcome::Deleted),
            Err(ForgeError::Status { status: 404, .. }) => Ok(DeleteOutcome::Gone),
            Err(e) => Err(e.into()),
        }
    }

    async fn upload_asset(
        &self,
        release_id: u64,
        name: &str,
        source: Box<dyn AsyncRead + Send + Unpin>,
        size: u64,
    ) -> Result<RemoteAsset> {
        self.upload_release_asset(release_id, name, source, size).await
    }

    async fn download_asset(&self, asset: &RemoteAsset, scratch: &Path) -> Result<DownloadedAsset> {
        self.download_release_asset(asset, scratch).await
    }

    async fn delete_asset(&self, asset_id: u64) -> Result<DeleteOutcome> {
        self.delete_release_asset(asset_id).await
    }

    fn capabilities(&self) -> ReleaseCaps {
        ReleaseCaps {
            drafts: true,
            prerelease: true,
            binary_assets: true,
        }
    }
}
