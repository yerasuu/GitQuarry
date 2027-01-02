//! Outbound calls to *this process's own* `gitquarry-core`'s loopback
//! `/_internal/*` API — never to another instance. Every call carries the
//! shared `internal_token` secret in the `X-Internal-Token` header, same
//! shape `gitquarry-federation`'s own `core_client.rs` already
//! establishes.

use anyhow::{Context, Result, bail};
use gitquarry_wire::MergeRequestMeta;
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use gitquarry_wire::tracker::{
    IssueFieldChoices, NamedAccount, NoticesRequest, NoticesResponse, NotifiedAccount, RepoLabelColor, RepoReader,
    RepoReaderResponse, RepoState, WorkflowState,
};
use serde::Deserialize;

#[derive(Clone)]
pub struct CoreClient {
    /// `gitquarry-tracker.toml`'s `core_internal_url`, already including the
    /// `/_internal` path segment (e.g. `http://127.0.0.1:8091/_internal`).
    base_url: String,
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

#[derive(Deserialize)]
struct RepoLabelsResponse {
    labels: Vec<String>,
    #[serde(default)]
    colors: Vec<RepoLabelColor>,
}

#[derive(Deserialize)]
struct RepoWorkflowStatesResponse {
    states: Vec<WorkflowState>,
}

#[derive(Deserialize)]
struct UserExistsResponse {
    exists: bool,
}

#[derive(Deserialize)]
struct UserAccountResponse {
    account: Option<NamedAccount>,
}

impl CoreClient {
    /// # Errors
    ///
    /// When the HTTP client can't be built ([`gitquarry_wire::ipc::loopback_client`]).
    pub fn new(base_url: String, internal_token: String) -> Result<Self> {
        Ok(Self {
            base_url,
            internal_token,
            http: gitquarry_wire::ipc::loopback_client().context("building the HTTP client for core")?,
        })
    }

    /// Values go through `query_pairs_mut` so an `&` or `=` inside one is
    /// percent-encoded instead of smuggling a second parameter to core.
    fn url(&self, path: &str, query: &[(&str, &str)]) -> Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&format!("{}{path}", self.base_url.trim_end_matches('/')))
            .with_context(|| format!("invalid core_internal_url {}", self.base_url))?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url)
    }

    fn get_request(&self, url: &reqwest::Url) -> reqwest::RequestBuilder {
        self.http.get(url.as_str()).signed(&self.internal_token)
    }

    fn post_request(&self, url: &reqwest::Url) -> reqwest::RequestBuilder {
        self.http.post(url.as_str()).signed(&self.internal_token)
    }

    /// `GET /_internal/repos/labels?uid=` — the label-name vocabulary
    /// `domain::issue::edit` validates against.
    pub async fn repo_labels(&self, uid: &str) -> Result<Vec<String>> {
        Ok(self.fetch_labels(uid).await?.labels)
    }

    /// The same `GET /_internal/repos/labels?uid=` read, with each label's
    /// colour; empty from a core that predates colours.
    pub async fn repo_label_colors(&self, uid: &str) -> Result<Vec<RepoLabelColor>> {
        Ok(self.fetch_labels(uid).await?.colors)
    }

    async fn fetch_labels(&self, uid: &str) -> Result<RepoLabelsResponse> {
        let url = self.url("/repos/labels", &[("uid", uid)])?;
        let resp = self
            .get_request(&url)
            .send()
            .await
            .with_context(|| CoreUnavailable(format!("couldn't reach core at {url}")))?;
        if !resp.status().is_success() {
            bail!(CoreUnavailable(format!("core at {url} returned {}", resp.status())));
        }
        resp.json()
            .await
            .with_context(|| CoreUnavailable(format!("core's response from {url} wasn't valid JSON")))
    }

    /// `GET /_internal/repos/workflow-states?uid=` — the repo's effective
    /// workflow (never empty: core answers the default pair for a repo that
    /// never edited it), in display order.
    pub async fn workflow_states(&self, uid: &str) -> Result<Vec<WorkflowState>> {
        let url = self.url("/repos/workflow-states", &[("uid", uid)])?;
        let resp = self
            .get_request(&url)
            .send()
            .await
            .with_context(|| CoreUnavailable(format!("couldn't reach core at {url}")))?;
        if !resp.status().is_success() {
            bail!(CoreUnavailable(format!("core at {url} returned {}", resp.status())));
        }
        let body: RepoWorkflowStatesResponse = resp
            .json()
            .await
            .with_context(|| CoreUnavailable(format!("core's response from {url} wasn't valid JSON")))?;
        Ok(body.states)
    }

    /// `GET /_internal/repos/issue-fields?uid=` — the repo's effective
    /// priorities (highest first) and kinds, neither ever empty.
    pub async fn issue_fields(&self, uid: &str) -> Result<IssueFieldChoices> {
        let url = self.url("/repos/issue-fields", &[("uid", uid)])?;
        let resp = self
            .get_request(&url)
            .send()
            .await
            .with_context(|| CoreUnavailable(format!("couldn't reach core at {url}")))?;
        if !resp.status().is_success() {
            bail!(CoreUnavailable(format!("core at {url} returned {}", resp.status())));
        }
        resp.json()
            .await
            .with_context(|| CoreUnavailable(format!("core's response from {url} wasn't valid JSON")))
    }

    /// `GET /_internal/users/exists?username=&uid=` — whether `username` is an
    /// account holding a grant on the repo `uid`, the only people an issue may
    /// be assigned to. One answer for "no such account" and "no grant", so
    /// the caller can't tell them apart.
    pub async fn can_be_assigned(&self, uid: &str, username: &str) -> Result<bool> {
        let url = self.url("/users/exists", &[("username", username), ("uid", uid)])?;
        let resp = self
            .get_request(&url)
            .send()
            .await
            .with_context(|| CoreUnavailable(format!("couldn't reach core at {url}")))?;
        if !resp.status().is_success() {
            bail!(CoreUnavailable(format!("core at {url} returned {}", resp.status())));
        }
        let body: UserExistsResponse = resp
            .json()
            .await
            .with_context(|| CoreUnavailable(format!("core's response from {url} wasn't valid JSON")))?;
        Ok(body.exists)
    }

    /// `GET /_internal/repos/reader?uid=&username=` — `username` as they are now
    /// on the repo `uid`, `None` if there is no such account or it can't read
    /// the repo.
    pub async fn repo_reader(&self, uid: &str, username: &str) -> Result<Option<RepoReader>> {
        let url = self.url("/repos/reader", &[("uid", uid), ("username", username)])?;
        let resp = self
            .get_request(&url)
            .send()
            .await
            .with_context(|| CoreUnavailable(format!("couldn't reach core at {url}")))?;
        if !resp.status().is_success() {
            bail!(CoreUnavailable(format!("core at {url} returned {}", resp.status())));
        }
        let body: RepoReaderResponse = resp
            .json()
            .await
            .with_context(|| CoreUnavailable(format!("core's response from {url} wasn't valid JSON")))?;
        Ok(body.reader)
    }

    /// `GET /_internal/repos/state?uid=`: whether the repo takes writes now, past
    /// every cache of core's; `None` if it is gone.
    pub async fn repo_state(&self, uid: &str) -> Result<Option<RepoState>> {
        let url = self.url("/repos/state", &[("uid", uid)])?;
        let resp = self
            .get_request(&url)
            .send()
            .await
            .with_context(|| CoreUnavailable(format!("couldn't reach core at {url}")))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            bail!(CoreUnavailable(format!("core at {url} returned {}", resp.status())));
        }
        resp.json()
            .await
            .map(Some)
            .with_context(|| CoreUnavailable(format!("core's response from {url} wasn't valid JSON")))
    }

    /// `GET /_internal/users/account?username=`: the account that holds
    /// `username` now, whatever its grants; `None` if none does. For the readers
    /// of a confidential issue, never for an answer.
    pub async fn account(&self, username: &str) -> Result<Option<NamedAccount>> {
        let url = self.url("/users/account", &[("username", username)])?;
        let resp = self
            .get_request(&url)
            .send()
            .await
            .with_context(|| CoreUnavailable(format!("couldn't reach core at {url}")))?;
        if !resp.status().is_success() {
            bail!(CoreUnavailable(format!("core at {url} returned {}", resp.status())));
        }
        let body: UserAccountResponse = resp
            .json()
            .await
            .with_context(|| CoreUnavailable(format!("core's response from {url} wasn't valid JSON")))?;
        Ok(body.account)
    }

    /// `GET /_internal/tracker/merge-request?uid=&number=` — used both by
    /// [`crate::domain::issue::close_referenced_by_merge_request`]'s
    /// "closes #N" text parse and by
    /// [`crate::domain::board::add_card`]'s MR-card existence check.
    pub async fn mr_summary(&self, uid: &str, number: u64) -> Result<Option<MergeRequestMeta>> {
        let url = self.url(
            "/tracker/merge-request",
            &[("uid", uid), ("number", &number.to_string())],
        )?;
        let resp = self
            .get_request(&url)
            .send()
            .await
            .with_context(|| CoreUnavailable(format!("couldn't reach core at {url}")))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            bail!(CoreUnavailable(format!("core at {url} returned {}", resp.status())));
        }
        resp.json()
            .await
            .map(Some)
            .with_context(|| CoreUnavailable(format!("core's response from {url} wasn't valid JSON")))
    }

    /// `POST /_internal/tracker/event` — forwards one of tracker's own
    /// domain events so core's `EventBus` stays the single source of truth
    /// (webhooks, future automation). Best-effort: logged, never fails the
    /// caller's own request over it.
    pub async fn push_event(&self, event: &gitquarry_wire::tracker::TrackerEvent) {
        let Ok(url) = self.url("/tracker/event", &[]) else {
            tracing::warn!(target: "gitquarry_tracker::core_client", "core_internal_url is not a valid URL");
            return;
        };
        match self.post_request(&url).json(event).send().await {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                tracing::warn!(target: "gitquarry_tracker::core_client", %url, status = %resp.status(), "core refused the pushed event");
            }
            Err(e) => {
                tracing::warn!(target: "gitquarry_tracker::core_client", %url, error = %format!("{e:#}"), "couldn't push event to core");
            }
        }
    }

    /// `POST /_internal/tracker/notices`: tells `request`'s recipients, and gives
    /// those who are an account that may read the issue. For no answer, as
    /// [`gitquarry_wire::tracker::NoticesResponse`] says.
    pub async fn notify(&self, request: &NoticesRequest) -> Result<Vec<NotifiedAccount>> {
        let url = self.url("/tracker/notices", &[])?;
        let resp = self
            .post_request(&url)
            .json(request)
            .send()
            .await
            .with_context(|| CoreUnavailable(format!("couldn't reach core at {url}")))?;
        if !resp.status().is_success() {
            bail!(CoreUnavailable(format!("core at {url} returned {}", resp.status())));
        }
        let body: NoticesResponse = resp
            .json()
            .await
            .with_context(|| CoreUnavailable(format!("core's response from {url} wasn't valid JSON")))?;
        Ok(body.notified)
    }
}
