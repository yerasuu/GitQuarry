//! GitHub REST API v3 (`api.github.com`) — the first, validated-against-a-
//! real-account [`super::ForgeApi`] implementation. GitLab/Codeberg follow
//! the same shape once this one's anti-loop bookkeeping is proven.

mod assets;
mod release;

use super::http::{ForgeHttp, read_json};
use super::{Conditional, ForgeApi, ForgeError, MrPatch, NewRemoteMr, Pacing, RemoteComment, RemoteMr, RemoteMrState};
use anyhow::{Context, Result, bail};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// github.com's API lives on its own host; every GitHub Enterprise Server
/// instance serves it under `/api/v3` on the same host as the repos. Which
/// one applies is decided by the mirror's own URL — a hardcoded
/// `api.github.com` sent an Enterprise mirror's token to github.com and
/// asked it about a repo path that only exists on the private instance.
const DOTCOM_API_BASE: &str = "https://api.github.com";
/// github.com takes asset uploads on their own host; an Enterprise Server
/// instance under `/api/uploads` next to `/api/v3`.
const DOTCOM_UPLOADS_BASE: &str = "https://uploads.github.com";
/// GitHub rejects requests with no `User-Agent` outright (403) — unlike
/// every other outbound call this codebase makes (loopback IPC
/// instances, which don't gate on it), this one's mandatory.
const USER_AGENT: &str = "gitquarry";
/// One request's page size, and how many pages a list call will walk
/// before giving up. Unpaginated single-page listings silently truncated
/// every MR thread past the first page — a repo's comment history is
/// exactly the kind of thing that outgrows one page and then quietly
/// stops syncing. The page cap is the backstop against a pathological
/// thread pinning a sync tick forever; hitting it logs rather than
/// pretending the listing was complete.
const PER_PAGE: usize = 100;
const MAX_PAGES: u32 = 20;

pub struct GitHubForge {
    api_base: String,
    /// Derived from `api_base`, never from a release's `upload_url`: the
    /// token goes with every upload, so its host is ours to decide, not
    /// the forge's answer's.
    uploads_base: String,
    asset_redirects: crate::RedirectPolicy,
    owner: String,
    repo: String,
    http: ForgeHttp,
}

impl GitHubForge {
    /// `remote_url` is `https://github.com/<owner>/<repo>[.git]` — already
    /// validated by `validate::validate_mirror_url` at save time (http(s)
    /// scheme, no control/whitespace chars), so this only ever has to parse
    /// the path, not re-validate the whole URL shape.
    pub fn new(remote_url: &str, token: &str) -> Result<Self> {
        Self::with_pacing(remote_url, token, Pacing::default())
    }

    /// [`Self::new`] with the caller's own rate-limit and write pacing.
    pub fn with_pacing(remote_url: &str, token: &str, pacing: Pacing) -> Result<Self> {
        super::check_authority(remote_url)?;
        let (owner, repo) = parse_owner_repo(remote_url)?;
        super::check_path_segment("repository owner", &owner)?;
        super::check_path_segment("repository name", &repo)?;
        let api_base = api_base_for(remote_url);
        let http = ForgeHttp::new(&api_base, token, pacing).context("building the GitHub HTTP client")?;
        Ok(GitHubForge {
            uploads_base: uploads_base_for(&api_base),
            api_base,
            asset_redirects: crate::RedirectPolicy::default(),
            owner,
            repo,
            http,
        })
    }

    /// One MR, sent as a conditional GET when `etag` is what an earlier
    /// fetch returned; a 304 costs nothing against GitHub's primary limit.
    ///
    /// # Errors
    ///
    /// A missing MR is a [`ForgeError::Status`] with status 404, like any
    /// other refusal, so a caller can downcast and tell them apart.
    pub async fn get_merge_request_if_changed(&self, number: u64, etag: Option<&str>) -> Result<Conditional<RemoteMr>> {
        let url = self.pulls_url(&format!("/{number}"));
        match self
            .http
            .send_conditional(self.request(Method::GET, &url), etag)
            .await?
        {
            Conditional::NotModified => Ok(Conditional::NotModified),
            Conditional::Fresh { value, etag } => Ok(Conditional::Fresh {
                value: read_json::<GhPullRequest>(value, &url).await?.into(),
                etag,
            }),
        }
    }

    fn pulls_url(&self, suffix: &str) -> String {
        format!("{}/repos/{}/{}/pulls{suffix}", self.api_base, self.owner, self.repo)
    }

    fn issues_url(&self, suffix: &str) -> String {
        format!("{}/repos/{}/{}/issues{suffix}", self.api_base, self.owner, self.repo)
    }

    fn request(&self, method: Method, url: &str) -> reqwest::RequestBuilder {
        self.request_accepting(method, url, "application/vnd.github+json")
    }

    /// [`Self::request`] with its own `Accept`: GitHub answers an asset's
    /// URL with its JSON or with its bytes depending on this header alone.
    fn request_accepting(&self, method: Method, url: &str, accept: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, url)
            .bearer_auth(self.http.token())
            .header("Accept", accept)
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", USER_AGENT)
    }
}

/// [`DOTCOM_API_BASE`] for a `github.com` URL, `<scheme>://<host>/api/v3`
/// for anything else (a GitHub Enterprise Server instance).
// `pub` for the same reason `parse_owner_repo` below is.
pub fn api_base_for(remote_url: &str) -> String {
    let rest = remote_url.split_once("://").map_or(remote_url, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let scheme = remote_url.split_once("://").map_or("https", |(scheme, _)| scheme);
    match host.trim_start_matches("www.") {
        "github.com" => DOTCOM_API_BASE.to_string(),
        _ => format!("{scheme}://{host}/api/v3"),
    }
}

fn uploads_base_for(api_base: &str) -> String {
    match api_base.strip_suffix("/api/v3") {
        Some(host) => format!("{host}/api/uploads"),
        None => DOTCOM_UPLOADS_BASE.to_string(),
    }
}

/// `https://github.com/<owner>/<repo>` or `.../<repo>.git`, `http://` too
/// (a self-hosted GitHub Enterprise instance behind plain http is
/// implausible but not this parser's job to reject — `validate_mirror_url`
/// already gates the scheme).
// `pub` (rather than private) so the extracted `tests/` integration test
// can still reach it -- used unconditionally by `GitHubForge::new` below,
// so this can't be `#[cfg(test)]`-gated away like a true test-only helper.
pub fn parse_owner_repo(remote_url: &str) -> Result<(String, String)> {
    let without_scheme = remote_url.split_once("://").map(|(_, rest)| rest).unwrap_or(remote_url);
    let path = without_scheme.split_once('/').map(|(_, rest)| rest).unwrap_or("");
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.trim_matches('/').splitn(2, '/');
    let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
        bail!("couldn't parse owner/repo out of GitHub mirror url: {remote_url}");
    };
    if owner.is_empty() || repo.is_empty() {
        bail!("couldn't parse owner/repo out of GitHub mirror url: {remote_url}");
    }
    Ok((owner.to_string(), repo.to_string()))
}

// `pub` (struct and fields) so the extracted `tests/` integration test can
// still construct these directly -- used unconditionally by this file's own
// deserialization/mapping code below, so can't be `#[cfg(test)]`-gated away
// like a true test-only helper.
#[derive(Debug, Deserialize)]
pub struct GhUser {
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub struct GhBranchRef {
    #[serde(rename = "ref")]
    pub branch: String,
}

#[derive(Debug, Deserialize)]
pub struct GhPullRequest {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    pub state: String,
    #[serde(default)]
    pub merged: bool,
    pub user: GhUser,
    pub head: GhBranchRef,
    pub base: GhBranchRef,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub merged_at: Option<String>,
    #[serde(default)]
    pub merged_by: Option<GhUser>,
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
}

impl From<GhPullRequest> for RemoteMr {
    fn from(mr: GhPullRequest) -> Self {
        let state = if mr.merged {
            RemoteMrState::Merged
        } else if mr.state == "closed" {
            RemoteMrState::Closed
        } else {
            RemoteMrState::Open
        };
        RemoteMr {
            number: mr.number,
            title: mr.title,
            body: mr.body.unwrap_or_default(),
            source_branch: mr.head.branch,
            target_branch: mr.base.branch,
            state,
            author: mr.user.login,
            created_at: mr.created_at,
            updated_at: mr.updated_at,
            merged_at: mr.merged_at,
            merged_by: mr.merged_by.map(|u| u.login),
            merge_commit_sha: mr.merge_commit_sha,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GhComment {
    id: u64,
    user: GhUser,
    body: String,
    created_at: String,
}

impl From<GhComment> for RemoteComment {
    fn from(c: GhComment) -> Self {
        RemoteComment {
            id: c.id,
            author: c.user.login,
            body: c.body,
            created_at: c.created_at,
        }
    }
}

#[derive(Debug, Serialize)]
struct GhNewPr<'a> {
    title: &'a str,
    body: &'a str,
    head: &'a str,
    base: &'a str,
}

#[derive(Debug, Default, Serialize)]
struct GhPatchPr<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct GhNewComment<'a> {
    body: &'a str,
}

impl GitHubForge {
    async fn get_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<(T, Option<String>)> {
        let resp = self.http.send(self.request(Method::GET, url)).await?;
        let next = super::next_link(resp.headers());
        Ok((read_json(resp, url).await?, next))
    }

    /// The next page's URL, refused unless it stays on this forge's API:
    /// the `Link` header is the server's choice, and following it blindly
    /// would let a forge point this server's token at another host. The URL
    /// is parsed so `..` segments are resolved before the path is compared;
    /// a textual prefix check accepted `<api_base>/../x`.
    fn checked_next(&self, next: Option<String>) -> Result<Option<String>> {
        let Some(url) = next else { return Ok(None) };
        let stays = reqwest::Url::parse(&url)
            .ok()
            .zip(reqwest::Url::parse(&self.api_base).ok())
            .is_some_and(|(link, base)| {
                link.origin() == base.origin()
                    && link
                        .path()
                        .starts_with(&format!("{}/", base.path().trim_end_matches('/')))
            });
        if !stays {
            bail!("GitHub pagination link leaves {}: {url}", self.api_base);
        }
        Ok(Some(url))
    }
}

#[async_trait::async_trait]
impl ForgeApi for GitHubForge {
    async fn list_merge_requests(&self, since: Option<&str>) -> Result<Vec<RemoteMr>> {
        // GitHub's `/pulls` list has no `since` filter of its own (unlike
        // `/issues`, which does) — sorted newest-updated-first instead, so a
        // cursor'd caller stops consuming as soon as it crosses `since`
        // instead of paging through the whole history every tick. Without a
        // cursor (a mirror's first tick) it does page, or the repo's older
        // MRs would never be discovered at all.
        let mut out = Vec::new();
        let mut url = self.pulls_url(&format!("?state=all&sort=updated&direction=desc&per_page={PER_PAGE}"));
        for _ in 0..MAX_PAGES {
            let (mrs, next): (Vec<GhPullRequest>, _) = self.get_json(&url).await?;
            let page_len = mrs.len();
            let before = out.len();
            out.extend(
                mrs.into_iter()
                    .map(RemoteMr::from)
                    .take_while(|mr| since.is_none_or(|since| !crate::stamp::later(since, &mr.updated_at))),
            );
            let crossed_cursor = out.len() - before < page_len;
            match self.checked_next(next)? {
                Some(next) if !crossed_cursor => url = next,
                _ => return Ok(out),
            }
        }
        warn!(
            max_pages = MAX_PAGES,
            "stopped listing GitHub MRs, older ones not synced"
        );
        Ok(out)
    }

    async fn get_merge_request(&self, number: u64) -> Result<Option<RemoteMr>> {
        match self.get_merge_request_if_changed(number, None).await {
            Ok(Conditional::Fresh { value, .. }) => Ok(Some(value)),
            Ok(Conditional::NotModified) => bail!("GitHub answered 304 to an unconditional GET of MR #{number}"),
            Err(e) if matches!(e.downcast_ref(), Some(ForgeError::Status { status: 404, .. })) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn create_merge_request(&self, new: NewRemoteMr) -> Result<RemoteMr> {
        let url = self.pulls_url("");
        let req = self.request(Method::POST, &url).json(&GhNewPr {
            title: &new.title,
            body: &new.body,
            head: &new.head,
            base: &new.base,
        });
        let resp = self.http.send(req).await?;
        Ok(read_json::<GhPullRequest>(resp, &url).await?.into())
    }

    async fn update_merge_request(&self, number: u64, patch: MrPatch) -> Result<()> {
        let url = self.pulls_url(&format!("/{number}"));
        // `Merged` isn't a settable `state` via this endpoint — GitHub only
        // ever transitions an MR to merged through the dedicated merge
        // endpoint (`accept_merge_request`); a caller asking to patch straight
        // to `Merged` is a caller bug, not something to silently reinterpret
        // here, so it's simply never sent.
        let state = match patch.state {
            Some(RemoteMrState::Open) => Some("open"),
            Some(RemoteMrState::Closed) => Some("closed"),
            Some(RemoteMrState::Merged) | None => None,
        };
        let req = self.request(Method::PATCH, &url).json(&GhPatchPr {
            title: patch.title.as_deref(),
            body: patch.body.as_deref(),
            state,
        });
        self.http.send(req).await?;
        Ok(())
    }

    async fn accept_merge_request(&self, number: u64) -> Result<RemoteMr> {
        let url = self.pulls_url(&format!("/{number}/merge"));
        let req = self.request(Method::PUT, &url).json(&serde_json::json!({}));
        self.http.send(req).await?;
        // The merge response itself only carries `{sha, merged, message}` —
        // not `merged_at`/`merged_by`, which `mark_merged_externally` also
        // wants — so this re-fetches the now-merged MR instead of mapping
        // the merge response directly.
        self.get_merge_request(number)
            .await?
            .with_context(|| format!("MR #{number} vanished right after merging"))
    }

    async fn list_comments(&self, number: u64) -> Result<Vec<RemoteComment>> {
        // GitHub models MR comments as issue comments — an MR *is* an issue
        // under the hood, same numbering.
        let mut out = Vec::new();
        let mut url = self.issues_url(&format!("/{number}/comments?per_page={PER_PAGE}"));
        for _ in 0..MAX_PAGES {
            let (comments, next): (Vec<GhComment>, _) = self.get_json(&url).await?;
            out.extend(comments.into_iter().map(RemoteComment::from));
            match self.checked_next(next)? {
                Some(next) => url = next,
                None => return Ok(out),
            }
        }
        warn!(
            mr = number,
            max_pages = MAX_PAGES,
            "stopped listing GitHub MR comments, the rest wasn't imported"
        );
        Ok(out)
    }

    async fn add_comment(&self, number: u64, body: &str) -> Result<RemoteComment> {
        let url = self.issues_url(&format!("/{number}/comments"));
        let resp = self
            .http
            .send(self.request(Method::POST, &url).json(&GhNewComment { body }))
            .await?;
        Ok(read_json::<GhComment>(resp, &url).await?.into())
    }
}
