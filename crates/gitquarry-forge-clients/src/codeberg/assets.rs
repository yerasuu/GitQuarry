//! Release attachments on Gitea/Forgejo: multipart uploads to the release's
//! `assets` endpoint, downloads through `/attachments/<uuid>` (which may
//! redirect to object storage), and deletion.
//!
//! A redirect is followed here rather than by the HTTP client, which follows
//! none: at most [`MAX_REDIRECTS`] hops, each target judged by the forge's
//! [`crate::RedirectPolicy`], and no hop carries the token.

use super::release::GtAsset;
use super::{Attachment, CodebergForge};
use crate::asset::{spool_download, upload_body};
use crate::http::{Expect, read_json, transfer_timeout, without_query};
use crate::{
    AssetError, DeleteOutcome, DownloadedAsset, ForgeError, MAX_ASSET_BYTES, RedirectPolicy, ReleaseApi, RemoteAsset,
    check_asset_name,
};
use anyhow::{Context, Result, anyhow, bail};
use reqwest::header::LOCATION;
use reqwest::multipart::{Form, Part};
use reqwest::{Method, Url};
use std::path::Path;
use tokio::io::AsyncRead;
use tokio::sync::oneshot::error::TryRecvError;

const MAX_REDIRECTS: usize = 3;
const OCTET_STREAM: &str = "application/octet-stream";
/// Gitea does not require a `User-Agent`, but the redirect target (object
/// storage, a CDN) may.
const USER_AGENT: &str = "gitquarry";

impl CodebergForge {
    /// Replaces [`RedirectPolicy::default`], the public internet only, for
    /// this forge's attachment downloads; credentials still never follow a
    /// redirect.
    #[must_use]
    pub fn with_asset_redirects(mut self, policy: RedirectPolicy) -> Self {
        self.asset_redirects = policy;
        self
    }

    /// Where attachment `id` lives. An id this client has not seen in a
    /// release answer (a fresh client, an id kept from an earlier sync) is
    /// looked up by listing every release once.
    async fn locate_attachment(&self, id: u64) -> Result<Option<Attachment>> {
        let find = || {
            self.attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&id)
                .cloned()
        };
        if let Some(found) = find() {
            return Ok(Some(found));
        }
        self.list_releases(None).await?;
        Ok(find())
    }

    pub(super) async fn upload_release_asset(
        &self,
        release_id: u64,
        name: &str,
        source: Box<dyn AsyncRead + Send + Unpin>,
        size: u64,
    ) -> Result<RemoteAsset> {
        check_asset_name(name)?;
        if size > MAX_ASSET_BYTES {
            return Err(AssetError::TooLarge { limit: MAX_ASSET_BYTES }.into());
        }
        let mut url = self.repo_api_url(&["releases", &release_id.to_string(), "assets"])?;
        url.query_pairs_mut().append_pair("name", name);
        let url = url.to_string();
        let (body, mut digest) = upload_body(source, size);
        let part = Part::stream_with_length(body, size)
            .file_name(name.to_string())
            .mime_str(OCTET_STREAM)
            .context("building the attachment part")?;
        let req = self
            .request(Method::POST, &url)
            .multipart(Form::new().part("attachment", part))
            .timeout(transfer_timeout(size));
        let resp = match self.http.send_transfer(req, Expect::Success).await {
            Ok(resp) => resp,
            // A source of the wrong length fails the request from inside
            // the body; its own error says so better than the transport's.
            Err(e) => match digest.try_recv() {
                Ok(Err(short)) => return Err(short.into()),
                Ok(Ok(_)) | Err(TryRecvError::Empty | TryRecvError::Closed) => return Err(e.into()),
            },
        };
        match digest.try_recv() {
            Ok(Ok(_)) => {}
            Ok(Err(short)) => return Err(short.into()),
            Err(TryRecvError::Empty | TryRecvError::Closed) => {
                bail!("upload of release asset {name:?} was answered before its body was sent whole")
            }
        }
        let stored = read_json::<GtAsset>(resp, &url).await?;
        self.attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                stored.id,
                Attachment {
                    release_id,
                    uuid: stored.uuid.clone(),
                },
            );
        let asset = RemoteAsset::from(stored);
        if asset.size != size {
            return Err(AssetError::SizeMismatch {
                expected: size,
                actual: asset.size,
            }
            .into());
        }
        Ok(asset)
    }

    pub(super) async fn download_release_asset(&self, asset: &RemoteAsset, scratch: &Path) -> Result<DownloadedAsset> {
        if asset.size > MAX_ASSET_BYTES {
            return Err(AssetError::TooLarge { limit: MAX_ASSET_BYTES }.into());
        }
        let Some(found) = self.locate_attachment(asset.id).await? else {
            bail!("release asset {} is not on {}/{}", asset.id, self.owner, self.repo);
        };
        let timeout = transfer_timeout(asset.size);
        // Built from this forge's own origin rather than the answer's
        // `browser_download_url`, which follows the instance's configured
        // root URL and may name another host than the one the token is
        // meant for.
        let mut at = Url::parse(&self.api_base).with_context(|| format!("Gitea API base {}", self.api_base))?;
        at.set_path("");
        at.path_segments_mut()
            .map_err(|()| anyhow!("Gitea API base {} cannot take a path", self.api_base))?
            .extend(["attachments", found.uuid.as_str()]);
        let req = self.request(Method::GET, at.as_str()).timeout(timeout);
        let mut resp = self.http.send_transfer(req, Expect::SuccessOrRedirect).await?;
        let mut hops = 0;
        while resp.status().is_redirection() {
            if hops == MAX_REDIRECTS {
                bail!("release asset {} redirected more than {MAX_REDIRECTS} times", asset.id);
            }
            let next = redirect_target(&resp, &at)?;
            let pinned = self.asset_redirects.pin(&next).await?;
            resp = self
                .http
                .fetch_without_credentials(next.clone(), &pinned, USER_AGENT, timeout)
                .await?;
            at = next;
            hops += 1;
        }
        spool_download(resp, asset, scratch).await
    }

    pub(super) async fn delete_release_asset(&self, asset_id: u64) -> Result<DeleteOutcome> {
        let Some(found) = self.locate_attachment(asset_id).await? else {
            return Ok(DeleteOutcome::Gone);
        };
        let url = self
            .repo_api_url(&[
                "releases",
                &found.release_id.to_string(),
                "assets",
                &asset_id.to_string(),
            ])?
            .to_string();
        match self.http.send(self.request(Method::DELETE, &url)).await {
            Ok(_) => {
                self.attachments
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&asset_id);
                Ok(DeleteOutcome::Deleted)
            }
            Err(ForgeError::Status { status: 404, .. }) => Ok(DeleteOutcome::Gone),
            Err(e) => Err(e.into()),
        }
    }
}

/// The `Location` of a 3xx, resolved against `at`. The value is left out
/// of the error: it may be a signed URL.
fn redirect_target(resp: &reqwest::Response, at: &Url) -> Result<Url> {
    let location = resp
        .headers()
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            anyhow!(
                "{} answered {} without a usable Location",
                without_query(at),
                resp.status()
            )
        })?;
    at.join(location)
        .map_err(|e| anyhow!("{} redirected to an unparsable Location: {e}", without_query(at)))
}
