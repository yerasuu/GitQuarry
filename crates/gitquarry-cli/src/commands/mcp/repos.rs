//! From the repo names the tools take to the uids the API takes.

use super::tools::{MAX_ITEMS, whole_page};
use crate::client::{Client, RepoName};
use crate::error::{Error, Result};
use reqwest::Url;
use rmcp::model::JsonObject;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long a uid is reused. An agent reads in bursts, so this spares most
/// lookups, and a name that went to another repo is soon followed.
const REUSED_FOR: Duration = Duration::from_secs(60);

/// The uids found lately, by repo name. Only names that were found, so a repo
/// the token has just been given shows at once.
#[derive(Default)]
pub struct Repos {
    found: Mutex<HashMap<String, Found>>,
}

struct Found {
    uid: String,
    at: Instant,
}

impl Repos {
    fn found(&self) -> MutexGuard<'_, HashMap<String, Found>> {
        self.found.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn known(&self, repo: &RepoName) -> Option<String> {
        self.found()
            .get(&repo.to_string())
            .filter(|found| found.at.elapsed() < REUSED_FOR)
            .map(|found| found.uid.clone())
    }

    /// Whether a call with `args` would reuse the uid of a repo it names.
    pub fn would_reuse(&self, args: &JsonObject) -> bool {
        named(args).any(|repo| self.known(&repo).is_some())
    }

    /// Makes the next use of the repos `args` names look them up again.
    pub fn forget(&self, args: &JsonObject) {
        for repo in named(args) {
            self.found().remove(&repo.to_string());
        }
    }

    pub async fn uid(&self, client: &Client, repo: &str) -> Result<String> {
        let repo = parse_name(repo)?;
        if let Some(uid) = self.known(&repo) {
            return Ok(uid);
        }
        let uid = look_up(client, &repo).await?;
        Ok(self.keep(&repo, uid))
    }

    fn keep(&self, repo: &RepoName, uid: String) -> String {
        let found = Found {
            uid: uid.clone(),
            at: Instant::now(),
        };
        self.found().insert(repo.to_string(), found);
        uid
    }

    pub async fn url(&self, client: &Client, repo: &str, segments: &[&str]) -> Result<Url> {
        let uid = self.uid(client, repo).await?;
        let mut path = vec!["repos", uid.as_str()];
        path.extend_from_slice(segments);
        client.url(&path)
    }

    /// `<repo>/issues/<segments>`. `GET /repos` lists nothing to a token without
    /// a `repo:*` scope, so the repo is then looked for among those `whoami`
    /// says the token names.
    pub async fn issues_url(&self, client: &Client, repo: &str, segments: &[&str]) -> Result<Url> {
        let uid = match self.uid(client, repo).await {
            Err(e) if e.is_not_found() => {
                let name = parse_name(repo)?;
                let uid = named_uid(client, &name).await?.ok_or(e)?;
                self.keep(&name, uid)
            }
            found => found?,
        };
        let mut path = vec!["repos", uid.as_str(), "issues"];
        path.extend_from_slice(segments);
        client.url(&path)
    }
}

fn named(args: &JsonObject) -> impl Iterator<Item = RepoName> {
    ["repo", "source_repo"]
        .into_iter()
        .filter_map(|key| args.get(key)?.as_str()?.parse().ok())
}

fn parse_name(raw: &str) -> Result<RepoName> {
    raw.parse().map_err(|e: String| Error::usage(e))
}

async fn look_up(client: &Client, repo: &RepoName) -> Result<String> {
    client.repo_uid(repo).await.map_err(|e| {
        if e.is_not_found() {
            e.with_hint("check the name (namespace/name); list_repos shows the repos this token can read")
        } else {
            e
        }
    })
}

async fn named_uid(client: &Client, repo: &RepoName) -> Result<Option<String>> {
    let full_name = repo.to_string();
    let mut cursor = None;
    loop {
        let mut body = whole_page(client, client.url(&["whoami"])?, Some(MAX_ITEMS), cursor).await?;
        let named = &mut body["scopes"];
        let items = named["items"].as_array().map(Vec::as_slice).unwrap_or_default();
        if let Some(uid) = items
            .iter()
            .find(|item| item["repo"] == full_name)
            .and_then(|item| item["repo_uid"].as_str())
        {
            return Ok(Some(uid.to_string()));
        }
        cursor = match named["next_cursor"].take() {
            Value::String(next) => Some(next),
            _ => return Ok(None),
        };
    }
}
