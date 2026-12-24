//! Release asset transfers on GitHub: uploads to the uploads host, downloads
//! through the API's redirect to a signed CDN URL, and deletion.
//!
//! The redirect is followed here rather than by the HTTP client, because
//! the client follows none (see `ForgeHttp::new`). The rule for a hop:
//!
//! - at most [`MAX_REDIRECTS`] of them, each `Location` resolved against
//!   the URL that answered it;
//! - the target allowed by the forge's [`RedirectPolicy`], which resolves
//!   its name and pins the connection to the addresses it checked: GitHub's
//!   CDN hosts are not a fixed list, so the address is what is judged;
//! - no hop carries the token or any header beyond `User-Agent`, not even
//!   one back on the API host: the signed query is the whole credential.

use super::release::GhAsset;
use super::{GitHubForge, USER_AGENT};
use crate::asset::{spool_download, upload_body};
use crate::http::{Expect, read_json, transfer_timeout, without_query};
use crate::{
    AssetError, DeleteOutcome, DownloadedAsset, ForgeError, MAX_ASSET_BYTES, RedirectPolicy, RemoteAsset,
    check_asset_name,
};
use anyhow::{Result, anyhow, bail};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, LOCATION};
use reqwest::{Method, Url};
use std::path::Path;
use tokio::io::AsyncRead;
use tokio::sync::oneshot::error::TryRecvError;

/// GitHub redirects an asset download once; the slack covers a CDN that
/// adds a hop of its own without letting a loop run on.
const MAX_REDIRECTS: usize = 3;
const OCTET_STREAM: &str = "application/octet-stream";

impl GitHubForge {
    /// Replaces [`RedirectPolicy::default`], the public internet only, for
    /// this forge's asset downloads; credentials still never follow a
    /// redirect.
    #[must_use]
    pub fn with_asset_redirects(mut self, policy: RedirectPolicy) -> Self {
        self.asset_redirects = policy;
        self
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
        let mut url = self.repo_url_on(&self.uploads_base, &["releases", &release_id.to_string(), "assets"])?;
        url.query_pairs_mut().append_pair("name", name);
        let url = url.to_string();
        let (body, mut digest) = upload_body(source, size);
        let req = self
            .request(Method::POST, &url)
            .header(CONTENT_TYPE, OCTET_STREAM)
            .header(CONTENT_LENGTH, size)
            .timeout(transfer_timeout(size))
            .body(body);
        let resp = match self.http.send_transfer(req, Expect::Success).await {
            Ok(resp) => resp,
            // A source of the wrong length fails the request from inside
            // the body; its own error says so better than the transport's.
            Err(e) => match digest.try_recv() {
                Ok(Err(short)) => return Err(short.into()),
                _ if refused_as_immutable(&e) => return Err(AssetError::Immutable.into()),
                Ok(Ok(_)) | Err(TryRecvError::Empty | TryRecvError::Closed) => return Err(e.into()),
            },
        };
        // Empty only if the body was not read to its declared length,
        // which a success answer should rule out.
        let sha256 = match digest.try_recv() {
            Ok(Ok(hex)) => hex,
            Ok(Err(short)) => return Err(short.into()),
            Err(TryRecvError::Empty | TryRecvError::Closed) => {
                bail!("upload of release asset {name:?} was answered before its body was sent whole")
            }
        };
        let asset = RemoteAsset::from(read_json::<GhAsset>(resp, &url).await?);
        if asset.size != size {
            return Err(AssetError::SizeMismatch { expected: size }.into());
        }
        if let Some(expected) = asset.sha256.as_deref()
            && !expected.eq_ignore_ascii_case(&sha256)
        {
            return Err(AssetError::DigestMismatch {
                asset_id: asset.id,
                expected: expected.to_string(),
            }
            .into());
        }
        Ok(asset)
    }

    pub(super) async fn download_release_asset(&self, asset: &RemoteAsset, scratch: &Path) -> Result<DownloadedAsset> {
        if asset.size > MAX_ASSET_BYTES {
            return Err(AssetError::TooLarge { limit: MAX_ASSET_BYTES }.into());
        }
        let timeout = transfer_timeout(asset.size);
        let mut at = self.repo_api_url(&["releases", "assets", &asset.id.to_string()])?;
        let req = self
            .request_accepting(Method::GET, at.as_str(), OCTET_STREAM)
            .timeout(timeout);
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
        let url = self
            .repo_api_url(&["releases", "assets", &asset_id.to_string()])?
            .to_string();
        match self.http.send(self.request(Method::DELETE, &url)).await {
            Ok(_) => Ok(DeleteOutcome::Deleted),
            Err(ForgeError::Status { status: 404, .. }) => Ok(DeleteOutcome::Gone),
            Err(ForgeError::Status { status: 422, .. }) => Ok(DeleteOutcome::Immutable),
            Err(e) => Err(e.into()),
        }
    }
}

/// Whether an upload was refused because the release is locked. GitHub
/// answers 422 to that and to a name already taken alike, and only the
/// message tells them apart; the URL in front of it is left out, since it
/// holds the repo's and the asset's own names.
fn refused_as_immutable(error: &ForgeError) -> bool {
    match error {
        ForgeError::Status { status: 422, body } => body
            .split_once(' ')
            .is_some_and(|(_url, answer)| answer.to_ascii_lowercase().contains("immutable")),
        ForgeError::Status { .. } | ForgeError::RateLimited { .. } | ForgeError::Transport(_) => false,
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
