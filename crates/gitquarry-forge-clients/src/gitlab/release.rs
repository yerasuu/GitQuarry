//! [`ReleaseApi`] over GitLab's `/projects/:id/releases` endpoints.
//!
//! GitLab has no release drafts or prereleases, and a release's assets are
//! links to files hosted elsewhere, not files. So releases map to
//! [`RemoteRelease`] with both flags false, no assets and a count of the
//! links, and [`ReleaseCaps`] says so for the sync to act on.

use super::{GitLabForge, MAX_PAGES};
use crate::http::read_json;
use crate::{
    Conditional, DeleteOutcome, DownloadedAsset, ForgeError, ReleaseApi, ReleaseCaps, ReleaseFields, RemoteAsset,
    RemoteRelease,
};
use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::AsyncRead;

/// GitLab's largest `per_page`.
const RELEASES_PER_PAGE: usize = 100;

/// A release's [`RemoteRelease::id`]: the first 8 bytes of the sha256 of its
/// tag, which GitLab's own key (the tag) cannot be squeezed into a `u64`
/// otherwise. Stable across processes, since the release link stores it.
fn release_id(tag: &str) -> u64 {
    let digest = Sha256::digest(tag.as_bytes());
    u64::from_le_bytes(digest[..8].try_into().expect("a sha256 is 32 bytes"))
}

/// `url` drops a `.` or `..` segment instead of encoding it, which would
/// silently turn a per-tag URL into its parent's.
fn check_tag(tag: &str) -> Result<()> {
    if tag.is_empty() || tag == "." || tag == ".." {
        bail!("invalid tag name {tag:?}");
    }
    Ok(())
}

impl GitLabForge {
    /// `<api_base>/projects/<project>/<segments...>`, each segment
    /// percent-encoded on its own. The project path is already encoded with
    /// `%2F` for its slashes, and stays as it is: a [`Url`] keeps the
    /// segments it was parsed with.
    fn project_url(&self, segments: &[&str]) -> Result<Url> {
        let mut url = Url::parse(&format!("{}/projects/{}", self.api_base, self.project_path))
            .with_context(|| format!("GitLab API base {}", self.api_base))?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("GitLab API base {} cannot take a path", self.api_base))?
            .extend(segments);
        Ok(url)
    }

    /// The next page's URL, refused unless it stays on this forge's API: the
    /// `Link` header is the server's choice, and following it blindly would
    /// let a forge point this server's token at another host.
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
            bail!("GitLab pagination link leaves {}: {url}", self.api_base);
        }
        Ok(Some(url))
    }

    /// The page after `current`: the `Link` header's, else one built from
    /// `X-Next-Page`, which GitLab sends too and which proxies strip less
    /// often than `Link`.
    fn next_page(&self, headers: &reqwest::header::HeaderMap, current: &str) -> Result<Option<String>> {
        if let Some(next) = self.checked_next(crate::next_link(headers))? {
            return Ok(Some(next));
        }
        let Some(page) = headers
            .get("x-next-page")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u32>().ok())
        else {
            return Ok(None);
        };
        let mut url = Url::parse(current).with_context(|| format!("GitLab page url {current}"))?;
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| k != "page")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(kept)
            .append_pair("page", &page.to_string());
        self.checked_next(Some(url.into()))
    }

    async fn get_page<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<(T, Option<String>)> {
        let resp = self.http.send(self.request(Method::GET, url)).await?;
        let next = self.next_page(resp.headers(), url)?;
        Ok((read_json(resp, url).await?, next))
    }

    /// Whether `tag` exists on the forge. Asked before a create because
    /// GitLab, given a tag it does not have and a `ref`, would create it;
    /// without a `ref` it refuses, but with a clearer error from here.
    async fn tag_exists(&self, tag: &str) -> Result<bool> {
        let url = self.project_url(&["repository", "tags", tag])?;
        match self.http.send(self.request(Method::GET, url.as_str())).await {
            Ok(_) => Ok(true),
            Err(ForgeError::Status { status: 404, .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn release_from(&self, release: GlRelease) -> RemoteRelease {
        let id = release_id(&release.tag_name);
        self.release_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, release.tag_name.clone());
        RemoteRelease {
            id,
            tag: release.tag_name,
            fields: ReleaseFields {
                title: release.name.unwrap_or_default(),
                notes: release.description.unwrap_or_default(),
                draft: false,
                prerelease: false,
            },
            created_at: release.created_at,
            published_at: release.released_at,
            updated_at: None,
            assets: Vec::new(),
            links: release.assets.links.len(),
        }
    }

    /// The tag a release id stands for, `None` when no release has it. An id
    /// this client has not seen in an answer (kept in a release link by an
    /// earlier client, after a 304 listed nothing) is looked up by listing
    /// every release once.
    async fn tag_of(&self, id: u64) -> Result<Option<String>> {
        let find = || {
            self.release_tags
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&id)
                .cloned()
        };
        if let Some(tag) = find() {
            return Ok(Some(tag));
        }
        self.list_releases(None).await?;
        Ok(find())
    }
}

/// Only counted: see the module docs.
#[derive(Debug, Default, Deserialize)]
struct GlAssets {
    #[serde(default)]
    links: Vec<serde::de::IgnoredAny>,
}

#[derive(Debug, Deserialize)]
struct GlRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    released_at: Option<String>,
    #[serde(default)]
    assets: GlAssets,
}

/// `ref` is never sent: the tag exists already, and omitting it keeps GitLab
/// from creating one.
#[derive(Debug, Serialize)]
struct GlNewRelease<'a> {
    tag_name: &'a str,
    name: &'a str,
    description: &'a str,
}

#[derive(Debug, Serialize)]
struct GlEditRelease<'a> {
    name: &'a str,
    description: &'a str,
}

#[async_trait::async_trait]
impl ReleaseApi for GitLabForge {
    async fn list_releases(&self, etag: Option<&str>) -> Result<Conditional<Vec<RemoteRelease>>> {
        let mut url = self.project_url(&["releases"])?;
        url.query_pairs_mut()
            .append_pair("per_page", &RELEASES_PER_PAGE.to_string());
        let url = url.to_string();
        let (resp, etag) = match self
            .http
            .send_conditional(self.request(Method::GET, &url), etag)
            .await?
        {
            Conditional::NotModified => return Ok(Conditional::NotModified),
            Conditional::Fresh { value, etag } => (value, etag),
        };
        let mut next = self.next_page(resp.headers(), &url)?;
        let mut out: Vec<RemoteRelease> = read_json::<Vec<GlRelease>>(resp, &url)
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
                    "GitLab release list of {} runs past {MAX_PAGES} pages",
                    self.project_path.replace("%2F", "/")
                );
            }
            let (releases, link): (Vec<GlRelease>, _) = self.get_page(&page).await?;
            out.extend(releases.into_iter().map(|r| self.release_from(r)));
            next = link;
            pages += 1;
        }
        Ok(Conditional::Fresh { value: out, etag: None })
    }

    async fn get_release_by_tag(&self, tag: &str) -> Result<Option<RemoteRelease>> {
        check_tag(tag)?;
        let url = self.project_url(&["releases", tag])?.to_string();
        match self.http.send(self.request(Method::GET, &url)).await {
            Ok(resp) => Ok(Some(self.release_from(read_json::<GlRelease>(resp, &url).await?))),
            Err(ForgeError::Status { status: 404, .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn get_release(&self, id: u64) -> Result<Option<RemoteRelease>> {
        match self.tag_of(id).await? {
            Some(tag) => self.get_release_by_tag(&tag).await,
            None => Ok(None),
        }
    }

    async fn create_release(&self, tag: &str, fields: &ReleaseFields) -> Result<RemoteRelease> {
        check_tag(tag)?;
        if fields.draft || fields.prerelease {
            bail!("GitLab releases have no draft or prerelease state");
        }
        if !self.tag_exists(tag).await? {
            bail!(
                "tag {tag:?} does not exist on {}; push it before creating its release",
                self.project_path.replace("%2F", "/")
            );
        }
        let url = self.project_url(&["releases"])?.to_string();
        let req = self.request(Method::POST, &url).json(&GlNewRelease {
            tag_name: tag,
            name: &fields.title,
            description: &fields.notes,
        });
        let resp = self.http.send(req).await?;
        Ok(self.release_from(read_json::<GlRelease>(resp, &url).await?))
    }

    async fn update_release(&self, id: u64, fields: &ReleaseFields) -> Result<RemoteRelease> {
        if fields.draft || fields.prerelease {
            bail!("GitLab releases have no draft or prerelease state");
        }
        let Some(tag) = self.tag_of(id).await? else {
            bail!(
                "no release of {} has the id {id}",
                self.project_path.replace("%2F", "/")
            );
        };
        let url = self.project_url(&["releases", &tag])?.to_string();
        let req = self.request(Method::PUT, &url).json(&GlEditRelease {
            name: &fields.title,
            description: &fields.notes,
        });
        let resp = self.http.send(req).await?;
        Ok(self.release_from(read_json::<GlRelease>(resp, &url).await?))
    }

    async fn delete_release(&self, id: u64) -> Result<DeleteOutcome> {
        let Some(tag) = self.tag_of(id).await? else {
            return Ok(DeleteOutcome::Gone);
        };
        let url = self.project_url(&["releases", &tag])?.to_string();
        match self.http.send(self.request(Method::DELETE, &url)).await {
            Ok(_) => Ok(DeleteOutcome::Deleted),
            Err(ForgeError::Status { status: 404, .. }) => Ok(DeleteOutcome::Gone),
            Err(e) => Err(e.into()),
        }
    }

    async fn upload_asset(
        &self,
        _release_id: u64,
        _name: &str,
        _source: Box<dyn AsyncRead + Send + Unpin>,
        _size: u64,
    ) -> Result<RemoteAsset> {
        bail!("GitLab releases hold links, not files: nothing to upload")
    }

    async fn download_asset(&self, _asset: &RemoteAsset, _scratch: &Path) -> Result<DownloadedAsset> {
        bail!("GitLab releases hold links, not files: nothing to download")
    }

    async fn delete_asset(&self, _asset_id: u64) -> Result<DeleteOutcome> {
        bail!("GitLab releases hold links, not files: nothing to delete")
    }

    fn capabilities(&self) -> ReleaseCaps {
        ReleaseCaps {
            drafts: false,
            prerelease: false,
            binary_assets: false,
        }
    }
}
