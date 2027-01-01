//! Outbound calls to *this process's own* `gitquarry-core`'s loopback
//! `/_internal/*` API (`docs/federation-binary-split-concept.md` section
//! 3B) — never to another instance (see [`crate::instance_client`] for
//! that). Every call carries the shared `internal_token` secret in the
//! `X-Internal-Token` header, matching the middleware
//! `gitquarry-core`'s `internal_api` module enforces.

use crate::entities::{AccessToken, TokenOwner};
use anyhow::{Context, Result, bail};
use axum::http::{HeaderMap, StatusCode};
use gitquarry_wire::ipc::{FORK_REQUEST_TIMEOUT, LOOPBACK_REQUEST_TIMEOUT, SignedRequestBuilderExt};
use gitquarry_wire::{MergeRequestMeta, MrDetail, MrList, RepoSummary, Uid};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::time::Duration;

/// Core's own refusals carry this body (`gitquarry_wire::ipc::json_error`).
#[derive(Deserialize)]
struct Refused {
    error: String,
}

/// Core understood the request and refused it: a missing merge request, a
/// branch that doesn't exist. Told apart from every other failure (an
/// unreachable core, a rejected `internal_token`, a storage error) because
/// it is the caller's to fix and its sentence is written for them.
#[derive(Debug)]
pub struct CoreRefusal {
    pub status: StatusCode,
    pub message: String,
}

impl std::fmt::Display for CoreRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CoreRefusal {}

#[derive(Clone)]
pub struct CoreClient {
    /// `gitquarry-federation.toml`'s `core_internal_url`, already including
    /// the `/_internal` path segment (e.g. `http://127.0.0.1:8090/_internal`).
    base_url: String,
    internal_token: String,
    http: reqwest::Client,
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

    /// Segments and query values are appended through `url`'s own encoders, so
    /// a `/`, `&` or `..` inside a caller-supplied name can't reroute the
    /// call or add a second parameter to what core sees.
    fn url(&self, segments: &[&str], query: &[(&str, &str)]) -> Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&self.base_url)
            .with_context(|| format!("invalid core_internal_url {}", self.base_url))?;
        url.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("core_internal_url {} can't carry a path", self.base_url))?
            .pop_if_empty()
            .extend(segments);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url)
    }

    /// # Errors
    ///
    /// A [`CoreRefusal`] when core answers 404 or 422 with its own JSON
    /// error; the same status without one comes from something that isn't
    /// core's internal API, and is a failure like any other.
    async fn post_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
        &self,
        segments: &[&str],
        body: &Req,
    ) -> Result<Resp> {
        self.post_json_within(LOOPBACK_REQUEST_TIMEOUT, segments, body).await
    }

    /// [`Self::post_json`] for a call core takes longer to answer.
    async fn post_json_within<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
        &self,
        timeout: Duration,
        segments: &[&str],
        body: &Req,
    ) -> Result<Resp> {
        let url = self.url(segments, &[])?;
        let resp = self
            .http
            .post(url.as_str())
            .signed(&self.internal_token)
            .timeout(timeout)
            .json(body)
            .send()
            .await
            .with_context(|| format!("couldn't reach core at {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            if matches!(status, StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY)
                && let Ok(refused) = resp.json::<Refused>().await
            {
                return Err(CoreRefusal {
                    status,
                    message: refused.error,
                }
                .into());
            }
            bail!("core at {url} returned {status}");
        }
        resp.json()
            .await
            .with_context(|| format!("core's response from {url} wasn't valid JSON"))
    }

    /// `None` for a 404 of core's own, which carries its JSON error.
    ///
    /// # Errors
    ///
    /// Any other failure, a 404 without that error included: it comes from
    /// whatever answers at a wrong `core_internal_url`, or from a core too old
    /// to have the route, and says nothing about what was asked for.
    async fn get_json<Resp: for<'de> Deserialize<'de>>(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<Option<Resp>> {
        Ok(self.get_with_headers(segments, query).await?.map(|(body, _)| body))
    }

    /// [`Self::get_json`] with the headers, where a listing says what it lacks.
    async fn get_with_headers<Resp: for<'de> Deserialize<'de>>(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<Option<(Resp, HeaderMap)>> {
        let url = self.url(segments, query)?;
        let resp = self
            .http
            .get(url.as_str())
            .signed(&self.internal_token)
            .send()
            .await
            .with_context(|| format!("couldn't reach core at {url}"))?;
        if resp.status() == StatusCode::NOT_FOUND {
            return resp
                .json::<Refused>()
                .await
                .map(|_| None)
                .with_context(|| format!("{url} isn't a route of core's internal API (is core_internal_url right?)"));
        }
        if !resp.status().is_success() {
            bail!("core at {url} returned {}", resp.status());
        }
        let headers = resp.headers().clone();
        resp.json()
            .await
            .map(|body| Some((body, headers)))
            .with_context(|| format!("core's response from {url} wasn't valid JSON"))
    }

    /// `POST /_internal/authorize` — the one place a real access decision
    /// ever gets made; see `entities::AccessToken`'s own doc comment on why
    /// this crate never computes a `Permission` itself. `require` is a
    /// lowercase string matching core's `auth::entities::Permission`'s
    /// serde representation (`"guest"`/`"reporter"`/`"developer"`/
    /// `"maintainer"`/`"owner"`).
    pub async fn authorize(&self, owner: &TokenOwner, repo: &str, require: &str) -> Result<bool> {
        #[derive(Serialize)]
        struct Req<'a> {
            username: &'a str,
            user_uid: &'a Uid,
            repo: &'a str,
            require: &'a str,
        }
        #[derive(Deserialize)]
        struct Resp {
            ok: bool,
        }
        let resp: Resp = self
            .post_json(
                &["authorize"],
                &Req {
                    username: &owner.username,
                    user_uid: &owner.uid,
                    repo,
                    require,
                },
            )
            .await?;
        Ok(resp.ok)
    }

    /// `POST /_internal/repos/authorize-and-summarize` — the token-scoped
    /// equivalent of [`Self::authorize`] that also hands back the repo's
    /// public metadata, for a `private`/`limited` repo a fine-grained
    /// `AccessToken` lists by uid (never by name — see
    /// `entities::AccessToken::repos`'s own doc comment). `None` if `ok`
    /// was false; never returns a summary without also having verified the
    /// caller is entitled to it.
    pub async fn authorize_and_summarize(
        &self,
        owner: &TokenOwner,
        uid: &Uid,
        require: &str,
    ) -> Result<Option<RepoSummary>> {
        #[derive(Serialize)]
        struct Req<'a> {
            username: &'a str,
            user_uid: &'a Uid,
            uid: &'a Uid,
            require: &'a str,
        }
        #[derive(Deserialize)]
        struct Resp {
            ok: bool,
            repo: Option<RepoSummary>,
        }
        let resp: Resp = self
            .post_json(
                &["repos", "authorize-and-summarize"],
                &Req {
                    username: &owner.username,
                    user_uid: &owner.uid,
                    uid,
                    require,
                },
            )
            .await?;
        Ok(if resp.ok { resp.repo } else { None })
    }

    /// `POST /_internal/repos/visible` — [`Self::public_repos`] plus each of
    /// `uids` that `owner` holds `require` on, in a single call: a token
    /// names up to a few hundred.
    ///
    /// # Errors
    ///
    /// Any repo core can't read included: the list is whole or it isn't given.
    pub async fn visible_repos(
        &self,
        owner: &TokenOwner,
        uids: &BTreeSet<Uid>,
        require: &str,
    ) -> Result<Vec<RepoSummary>> {
        #[derive(Serialize)]
        struct Req<'a> {
            username: &'a str,
            user_uid: &'a Uid,
            uids: &'a BTreeSet<Uid>,
            require: &'a str,
        }
        self.post_json(
            &["repos", "visible"],
            &Req {
                username: &owner.username,
                user_uid: &owner.uid,
                uids,
                require,
            },
        )
        .await
    }

    /// `GET /_internal/repos/public` — every repo core currently exposes
    /// publicly.
    ///
    /// # Errors
    ///
    /// Any 404 included: core has no "not found" for a listing, and an empty
    /// one would pass for an instance with nothing public.
    pub async fn public_repos(&self) -> Result<Vec<RepoSummary>> {
        self.get_json(&["repos", "public"], &[])
            .await?
            .context("core answered 404 to /repos/public")
    }

    /// `GET /_internal/repos/public/{name}` — `None` if `name` doesn't
    /// exist or isn't `Public`.
    pub async fn public_repo(&self, name: &str) -> Result<Option<RepoSummary>> {
        // `Url` resolves dot segments even when pushed one by one, which
        // would let a name walk out of `/repos/public`.
        if name.split('/').any(|part| part == "." || part == "..") {
            bail!("repo name {name:?} has a dot segment");
        }
        let segments: Vec<&str> = ["repos", "public"].into_iter().chain(name.split('/')).collect();
        self.get_json(&segments, &[]).await
    }

    /// `GET /_internal/repos/uid-for-name?name=` — see
    /// `crate::entities::AccessToken::repos`'s own doc comment on why this
    /// is needed at all: a token scopes itself by uid, but every external
    /// PR-proxy call carries a repo *name*.
    pub async fn uid_for_name(&self, name: &str) -> Result<Option<Uid>> {
        #[derive(Deserialize)]
        struct Resp {
            uid: String,
        }
        let resp: Option<Resp> = self.get_json(&["repos", "uid-for-name"], &[("name", name)]).await?;
        Ok(resp.map(|r| Uid::from(r.uid)))
    }

    /// `GET /_internal/token-lifetime` — the most days a new token may live:
    /// the operator sets it in core's config, which this process never reads.
    pub async fn max_token_lifetime_days(&self) -> Result<u32> {
        #[derive(Deserialize)]
        struct Resp {
            max_days: u32,
        }
        let resp: Resp = self
            .get_json(&["token-lifetime"], &[])
            .await?
            .context("core answered 404 to /token-lifetime")?;
        Ok(resp.max_days)
    }

    /// `GET /_internal/merge-requests/list?repo=[&before=]` — the newest MRs on
    /// `repo`, of those numbered below `before` when given; core bounds how many.
    ///
    /// # Errors
    ///
    /// A [`CoreRefusal`] with a 404 when `repo` doesn't exist, so that a repo
    /// deleted since it was authorized isn't one without merge requests.
    pub async fn list_merge_requests(&self, repo: &str, before: Option<u64>) -> Result<MrList> {
        let before = before.map(|before| before.to_string());
        let mut query = vec![("repo", repo)];
        query.extend(before.as_deref().map(|before| ("before", before)));
        self.get_with_headers(&["merge-requests", "list"], &query)
            .await?
            .map(|(items, headers)| MrList::from_parts(items, &headers))
            .ok_or_else(|| {
                CoreRefusal {
                    status: StatusCode::NOT_FOUND,
                    message: "no such repo".to_string(),
                }
                .into()
            })
    }

    /// `GET /_internal/merge-requests?repo=&number=` — one MR plus the
    /// newest of its comments and reviews; core bounds how many.
    pub async fn merge_request_detail(&self, repo: &str, number: u64) -> Result<Option<MrDetail>> {
        self.get_json(&["merge-requests"], &[("repo", repo), ("number", &number.to_string())])
            .await
    }

    /// `POST /_internal/merge-requests` — caller has already authorized
    /// `author` on `repo` via [`Self::authorize`], same division of labor
    /// `gitquarry-core`'s own `internal_api` module doc comment describes.
    pub async fn create_merge_request(&self, req: &CreateMergeRequest<'_>) -> Result<MergeRequestMeta> {
        self.post_json(&["merge-requests"], req).await
    }

    pub async fn comment_merge_request(&self, repo: &str, number: u64, author: &TokenOwner, body: &str) -> Result<()> {
        #[derive(Serialize)]
        struct Req<'a> {
            repo: &'a str,
            number: u64,
            author: &'a str,
            author_uid: &'a Uid,
            body: &'a str,
        }
        #[derive(Deserialize)]
        struct Resp {
            #[allow(dead_code)]
            ok: bool,
        }
        let _: Resp = self
            .post_json(
                &["merge-requests", "comment"],
                &Req {
                    repo,
                    number,
                    author: &author.username,
                    author_uid: &author.uid,
                    body,
                },
            )
            .await?;
        Ok(())
    }

    pub async fn merge_merge_request(
        &self,
        repo: &str,
        number: u64,
        merged_by: &TokenOwner,
        strategy: gitquarry_wire::MergeStrategy,
        token: &AccessToken,
    ) -> Result<MergeResult> {
        /// Core looks for it again right before the merge lands.
        #[derive(Serialize)]
        struct Token<'a> {
            uid: &'a Uid,
            token_hash: &'a str,
            expires_at: Option<&'a str>,
        }
        #[derive(Serialize)]
        struct Req<'a> {
            repo: &'a str,
            number: u64,
            merged_by: &'a str,
            merged_by_uid: &'a Uid,
            strategy: gitquarry_wire::MergeStrategy,
            token: Token<'a>,
        }
        self.post_json(
            &["merge-requests", "merge"],
            &Req {
                repo,
                number,
                merged_by: &merged_by.username,
                merged_by_uid: &merged_by.uid,
                strategy,
                token: Token {
                    uid: &token.uid,
                    token_hash: &token.token_hash,
                    expires_at: token.expires_at.as_deref(),
                },
            },
        )
        .await
    }
}

#[derive(Serialize)]
pub struct CreateMergeRequest<'a> {
    pub repo: &'a str,
    pub source_repo: &'a str,
    pub source_branch: &'a str,
    pub target_branch: &'a str,
    pub title: &'a str,
    pub description: &'a str,
    pub author: &'a str,
    pub author_uid: &'a Uid,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MergeResult {
    Merged {
        merged: bool,
        sha: String,
    },
    Conflict {
        merged: bool,
        conflicting_paths: Vec<String>,
    },
}

#[derive(Serialize)]
pub struct ForkFromRemote<'a> {
    pub source_git_base_url: &'a str,
    pub source_repo_name: &'a str,
    pub dest_full_name: &'a str,
    /// `"user"` or `"group"` — matches core's `DestOwnerKind` serde repr.
    pub dest_owner_kind: &'a str,
    pub dest_owner_uid: &'a Uid,
    pub description: Option<String>,
    pub peer_label: &'a str,
    pub acting_username: &'a str,
    /// Core acts only for this account, and not for another that takes the name.
    pub acting_uid: &'a Uid,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ForkOutcome {
    pub ok: bool,
    pub repo_uid: Option<String>,
    pub reason: Option<String>,
}

impl CoreClient {
    /// `POST /_internal/repos/fork-from-remote` — see
    /// `crate::domain::fork::request_fork`, the one caller.
    pub async fn fork_from_remote(&self, req: &ForkFromRemote<'_>) -> Result<ForkOutcome> {
        self.post_json_within(FORK_REQUEST_TIMEOUT, &["repos", "fork-from-remote"], req)
            .await
    }
}
