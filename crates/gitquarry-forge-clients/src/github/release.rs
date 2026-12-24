//! [`ReleaseApi`] over GitHub's REST releases endpoints
//! (`docs/external-mirror-concept.md` §9.2, §9.4). Asset transfers live in
//! [`super::assets`]; here assets are only read back as part of a release.

use super::{GitHubForge, MAX_PAGES, PER_PAGE};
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

impl GitHubForge {
    /// `<api_base>/repos/<owner>/<repo>/<segments...>`, each segment
    /// percent-encoded on its own: a tag may hold `/`, `?` or `#`, and
    /// splicing it into a string would address a different endpoint.
    pub(super) fn repo_api_url(&self, segments: &[&str]) -> Result<Url> {
        self.repo_url_on(&self.api_base, segments)
    }

    /// [`Self::repo_api_url`] on another base of the same forge (its
    /// uploads host).
    pub(super) fn repo_url_on(&self, base: &str, segments: &[&str]) -> Result<Url> {
        let mut url = Url::parse(base).with_context(|| format!("GitHub API base {base}"))?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("GitHub API base {base} cannot take a path"))?
            .pop_if_empty()
            .extend(["repos", self.owner.as_str(), self.repo.as_str()])
            .extend(segments);
        Ok(url)
    }

    /// Whether `tag` exists as a ref on the forge. Asked before a create
    /// because GitHub, given a tag it does not have, creates it from the
    /// default branch rather than refusing.
    async fn tag_exists(&self, tag: &str) -> Result<bool> {
        let url = self.repo_api_url(&["git", "ref", "tags", tag])?;
        match self.http.send(self.request(Method::GET, url.as_str())).await {
            Ok(_) => Ok(true),
            Err(ForgeError::Status { status: 404, .. }) => Ok(false),
            Err(e) => Err(e.into()),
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
struct GhRelease {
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
    updated_at: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhAsset {
    id: u64,
    name: String,
    size: u64,
    /// `sha256:<hex>`; absent on assets uploaded before GitHub started
    /// computing digests.
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    state: String,
}

impl From<GhRelease> for RemoteRelease {
    fn from(r: GhRelease) -> Self {
        RemoteRelease {
            id: r.id,
            tag: r.tag_name,
            fields: ReleaseFields {
                title: r.name.unwrap_or_default(),
                notes: r.body.unwrap_or_default(),
                draft: r.draft,
                prerelease: r.prerelease,
            },
            created_at: r.created_at,
            published_at: r.published_at,
            updated_at: r.updated_at,
            assets: r.assets.into_iter().map(RemoteAsset::from).collect(),
            links: 0,
        }
    }
}

impl From<GhAsset> for RemoteAsset {
    fn from(a: GhAsset) -> Self {
        RemoteAsset {
            id: a.id,
            name: a.name,
            size: a.size,
            sha256: a
                .digest
                .as_deref()
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(str::to_string),
            state: a.state,
        }
    }
}

/// `make_latest: "legacy"` lets GitHub pick the latest release by date
/// and version, so back-filling old releases does not mark the oldest one
/// as latest. `target_commitish` and `generate_release_notes` are never
/// sent: the first would create a missing tag from the default branch, the
/// second would replace the notes being copied.
#[derive(Debug, Serialize)]
struct GhNewRelease<'a> {
    tag_name: &'a str,
    name: &'a str,
    body: &'a str,
    draft: bool,
    prerelease: bool,
    make_latest: &'static str,
}

#[derive(Debug, Serialize)]
struct GhEditRelease<'a> {
    name: &'a str,
    body: &'a str,
    draft: bool,
    prerelease: bool,
}

#[async_trait::async_trait]
impl ReleaseApi for GitHubForge {
    async fn list_releases(&self, etag: Option<&str>) -> Result<Conditional<Vec<RemoteRelease>>> {
        let mut url = self.repo_api_url(&["releases"])?;
        url.query_pairs_mut().append_pair("per_page", &PER_PAGE.to_string());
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
        let mut out: Vec<RemoteRelease> = read_json::<Vec<GhRelease>>(resp, &url)
            .await?
            .into_iter()
            .map(RemoteRelease::from)
            .collect();
        if next.is_none() {
            return Ok(Conditional::Fresh { value: out, etag });
        }
        let mut pages = 1;
        while let Some(page) = next {
            if pages == MAX_PAGES {
                bail!(
                    "GitHub release list of {}/{} runs past {MAX_PAGES} pages",
                    self.owner,
                    self.repo
                );
            }
            let (releases, link): (Vec<GhRelease>, _) = self.get_json(&page).await?;
            out.extend(releases.into_iter().map(RemoteRelease::from));
            next = self.checked_next(link)?;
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
        let release = RemoteRelease::from(read_json::<GhRelease>(resp, &url).await?);
        // GitHub resolves only published releases by tag; a server that
        // answers with a draft anyway would break the contract callers
        // rely on to tell drafts apart.
        Ok(Some(release).filter(|r| !r.fields.draft))
    }

    async fn get_release(&self, id: u64) -> Result<Option<RemoteRelease>> {
        let url = self.repo_api_url(&["releases", &id.to_string()])?.to_string();
        match self.http.send(self.request(Method::GET, &url)).await {
            Ok(resp) => Ok(Some(read_json::<GhRelease>(resp, &url).await?.into())),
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
        let req = self.request(Method::POST, &url).json(&GhNewRelease {
            tag_name: tag,
            name: &fields.title,
            body: &fields.notes,
            draft: fields.draft,
            prerelease: fields.prerelease,
            make_latest: "legacy",
        });
        let resp = self.http.send(req).await?;
        Ok(read_json::<GhRelease>(resp, &url).await?.into())
    }

    async fn update_release(&self, id: u64, fields: &ReleaseFields) -> Result<RemoteRelease> {
        let url = self.repo_api_url(&["releases", &id.to_string()])?.to_string();
        let req = self.request(Method::PATCH, &url).json(&GhEditRelease {
            name: &fields.title,
            body: &fields.notes,
            draft: fields.draft,
            prerelease: fields.prerelease,
        });
        let resp = self.http.send(req).await?;
        Ok(read_json::<GhRelease>(resp, &url).await?.into())
    }

    async fn delete_release(&self, id: u64) -> Result<DeleteOutcome> {
        let url = self.repo_api_url(&["releases", &id.to_string()])?.to_string();
        match self.http.send(self.request(Method::DELETE, &url)).await {
            Ok(_) => Ok(DeleteOutcome::Deleted),
            Err(ForgeError::Status { status: 404, .. }) => Ok(DeleteOutcome::Gone),
            // GitHub's answer for a release locked by its immutable-releases
            // setting (§9.3): permanent, so it is an outcome, not an error
            // the sweep would retry.
            Err(ForgeError::Status { status: 422, .. }) => Ok(DeleteOutcome::Immutable),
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
