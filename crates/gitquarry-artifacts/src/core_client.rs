//! Outbound calls to *this process's own* `gitquarry-core`'s loopback
//! `/_internal/*` API — never to another instance. Every call carries the
//! shared `internal_token` secret in the `X-Internal-Token` header,
//! matching the middleware `gitquarry-core`'s `internal_api` module
//! enforces (its own `artifacts`-scoped instance of that server, per
//! `docs/artifacts-concept.md`'s IPC design decision).

use anyhow::{Context, Result, anyhow, bail};
use gitquarry_wire::artifacts::{NamespacePermissionRequest, NamespacePermissionResponse, PackageRemovalReport};
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use reqwest::Url;
use serde::Serialize;

#[derive(Clone)]
pub struct CoreClient {
    /// `gitquarry-artifacts.toml`'s `core_internal_url`, already including
    /// the `/_internal` path segment.
    base_url: Url,
    internal_token: String,
    http: reqwest::Client,
}

/// Marks an error as a failed call to core, so `web` can answer it with 502
/// instead of 500. It is the outermost error of whatever a [`CoreClient`]
/// call returns, which is what `anyhow::Error::downcast_ref` looks at.
#[derive(Debug)]
pub(crate) struct CoreUnavailable(String);

impl std::fmt::Display for CoreUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CoreUnavailable {}

impl CoreClient {
    /// # Errors
    ///
    /// When `base_url` isn't an absolute URL that can take path segments, or
    /// the HTTP client can't be built ([`gitquarry_wire::ipc::loopback_client`]).
    pub fn new(base_url: String, internal_token: String) -> Result<Self> {
        let base_url = Url::parse(&base_url).with_context(|| format!("invalid core_internal_url {base_url}"))?;
        if base_url.cannot_be_a_base() {
            bail!("invalid core_internal_url {base_url}: not a base URL");
        }
        Ok(Self {
            base_url,
            internal_token,
            http: gitquarry_wire::ipc::loopback_client().context("building the HTTP client for core")?,
        })
    }

    /// Segments go through `path_segments_mut`, so one holding a `/`, `?` or
    /// `#` is percent-encoded instead of reaching another route.
    fn url(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .map_err(|()| anyhow!("invalid core_internal_url {}: not a base URL", self.base_url))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    /// `POST /_internal/artifacts/namespace-permission` — the one place a
    /// real access decision gets made; see
    /// `gitquarry_core::internal_api::handler_artifacts_namespace_permission`'s
    /// own doc comment.
    ///
    /// Fails closed: `Ok(true)` only from a 2xx whose body says `"ok": true`.
    /// A 404 is an error too, not a denial, since core's router also answers
    /// 404 when its `[artifacts]` routes aren't mounted.
    ///
    /// # Errors
    ///
    /// `CoreUnavailable` when core can't be reached, times out
    /// ([`gitquarry_wire::ipc::LOOPBACK_REQUEST_TIMEOUT`]), answers a non-2xx
    /// status, or its body isn't a [`NamespacePermissionResponse`].
    pub async fn namespace_permission(&self, request: &NamespacePermissionRequest) -> Result<bool> {
        let url = self.url(&["artifacts", "namespace-permission"])?;
        let resp = self.post(&url, request).await?;
        let body: NamespacePermissionResponse = resp
            .json()
            .await
            .with_context(|| CoreUnavailable(format!("core's response from {url} wasn't valid JSON")))?;
        Ok(body.ok)
    }

    /// `POST /_internal/artifacts/package-removal`: a delete, for core's
    /// audit trail.
    ///
    /// # Errors
    ///
    /// `CoreUnavailable`, as [`Self::namespace_permission`].
    pub async fn report_removal(&self, report: &PackageRemovalReport) -> Result<()> {
        let url = self.url(&["artifacts", "package-removal"])?;
        self.post(&url, report).await?;
        Ok(())
    }

    /// Any answer but a 2xx is an error.
    async fn post<T: Serialize>(&self, url: &Url, body: &T) -> Result<reqwest::Response> {
        let resp = self
            .http
            .post(url.as_str())
            .signed(&self.internal_token)
            .json(body)
            .send()
            .await
            .with_context(|| CoreUnavailable(format!("couldn't reach core at {url}")))?;
        if !resp.status().is_success() {
            bail!(CoreUnavailable(format!("core at {url} returned {}", resp.status())));
        }
        Ok(resp)
    }
}
