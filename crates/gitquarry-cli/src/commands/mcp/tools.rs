//! The tools: what each is called and takes, and the `/_api/v1` read it
//! makes. An argument struct is both the parser and the published schema, so
//! the two can't disagree; its doc comments are what the model reads.

use super::cut;
use crate::client::{Client, RepoName, append_query};
use crate::error::{Error, Result};
use reqwest::Url;
use rmcp::model::{self, JsonObject, ToolAnnotations};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Items in one page when the call names no `limit`; the API's own default
/// is 50.
const DEFAULT_ITEMS: u32 = 20;
const MAX_ITEMS: u32 = 100;

#[derive(Debug, Clone, Copy)]
pub enum Tool {
    Whoami,
    ListRepos,
    GetRepo,
    GetTree,
    GetBlob,
    SearchCode,
    Search,
    ListCommits,
    GetDiff,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WhoamiArgs {
    /// Repos per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `scopes.next_cursor` of the previous page
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListReposArgs {
    /// Only repos directly under this user or group
    namespace: Option<String>,
    /// Items per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `next_cursor` of the previous page
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetRepoArgs {
    /// The repo, as namespace/name
    repo: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetTreeArgs {
    /// The repo, as namespace/name
    repo: String,
    /// Directory, from the repo root (default: the root)
    path: Option<String>,
    /// Branch, tag or commit (default: the default branch)
    rev: Option<String>,
    /// Items per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `next_cursor` of the previous page; pass its `revision` as `rev` too
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetBlobArgs {
    /// The repo, as namespace/name
    repo: String,
    /// File, from the repo root
    path: String,
    /// Branch, tag or commit (default: the default branch)
    rev: Option<String>,
    /// First line to read, from 1 (default 1)
    #[schemars(range(min = 1))]
    start: Option<u64>,
    /// Last line to read, inclusive (default: 400 lines from `start`; at most 2000)
    #[schemars(range(min = 1))]
    end: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SearchCodeArgs {
    /// The repo, as namespace/name
    repo: String,
    /// The text to find: a fixed string within one line, not a pattern
    query: String,
    /// Only under this path
    path: Option<String>,
    /// Branch, tag or commit (default: the default branch)
    rev: Option<String>,
    /// Match regardless of case (default false)
    ignore_case: Option<bool>,
    /// Items per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `next_cursor` of the previous page; pass its `revision` as `rev` too
    cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
enum SearchKind {
    Repos,
    Commits,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    /// The text to find: a fixed string ignoring case, not a pattern
    query: String,
    /// `repos` matches name, description and topics; `commits` matches subjects
    #[serde(rename = "type")]
    kind: SearchKind,
    /// Only this repo, as namespace/name
    repo: Option<String>,
    /// Only repos directly under this user or group
    namespace: Option<String>,
    /// Items per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `next_cursor` of the previous page
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListCommitsArgs {
    /// The repo, as namespace/name
    repo: String,
    /// Only commits touching this path
    path: Option<String>,
    /// Start from this branch, tag or commit (default: the default branch)
    rev: Option<String>,
    /// Leave out commits reachable from this branch, tag or commit
    since: Option<String>,
    /// Items per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `next_cursor` of the previous page; pass its `revision` as `rev` too
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetDiffArgs {
    /// The repo, as namespace/name
    repo: String,
    /// The old side: branch, tag or commit
    base: String,
    /// The new side (default: the default branch)
    rev: Option<String>,
    /// Only this file or directory
    path: Option<String>,
    /// First line of the patch to answer, from 1 (default 1)
    #[schemars(range(min = 1))]
    start: Option<u64>,
    /// Lines of the patch to answer (default 400)
    #[schemars(range(min = 1, max = 2000))]
    lines: Option<u32>,
}

impl Tool {
    /// In the order `tools/list` answers, which must stay the same between
    /// calls: clients cache the list and models are prompted with it.
    pub const ALL: [Tool; 9] = [
        Tool::Whoami,
        Tool::ListRepos,
        Tool::GetRepo,
        Tool::GetTree,
        Tool::GetBlob,
        Tool::SearchCode,
        Tool::Search,
        Tool::ListCommits,
        Tool::GetDiff,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Tool::Whoami => "whoami",
            Tool::ListRepos => "list_repos",
            Tool::GetRepo => "get_repo",
            Tool::GetTree => "get_tree",
            Tool::GetBlob => "get_blob",
            Tool::SearchCode => "search_code",
            Tool::Search => "search",
            Tool::ListCommits => "list_commits",
            Tool::GetDiff => "get_diff",
        }
    }

    /// Whether the tool is any use only to a token with a `repo:*` scope.
    pub fn needs_repo_scope(self) -> bool {
        !matches!(self, Tool::Whoami)
    }

    pub fn definition(self) -> model::Tool {
        let tool = |description: &'static str| model::Tool::new(self.name(), description, JsonObject::new());
        let tool = match self {
            Tool::Whoami => tool(
                "Show whose token this is, its scopes and expiry, and the repos it names with the permission and paths it has on each.",
            )
            .with_input_schema::<WhoamiArgs>(),
            Tool::ListRepos => tool("List the repos this token can read.").with_input_schema::<ListReposArgs>(),
            Tool::GetRepo => tool(
                "Show one repo: description, visibility, default branch, permission and clone URLs.",
            )
            .with_input_schema::<GetRepoArgs>(),
            Tool::GetTree => tool("List a directory of a repo, not its subdirectories.").with_input_schema::<GetTreeArgs>(),
            Tool::GetBlob => tool(
                "Read a text file of a repo, or some of its lines. A long file comes back `truncated` with the `next_start` to go on from; a binary one has null `content`.",
            )
            .with_input_schema::<GetBlobArgs>(),
            Tool::SearchCode => tool(
                "Find the lines of one repo's files that contain a text. `truncated` means more lines match than the server scans: narrow the path or the query.",
            )
            .with_input_schema::<SearchCodeArgs>(),
            Tool::Search => tool(
                "Find repos, or commits by subject, across the repos this token can read. A page can be short, even empty, and still have a `next_cursor`. For file contents use search_code.",
            )
            .with_input_schema::<SearchArgs>(),
            Tool::ListCommits => tool("List a repo's commits, newest first.").with_input_schema::<ListCommitsArgs>(),
            Tool::GetDiff => tool(
                "Show what changed between two revisions of a repo: the files, and a unified patch. A long patch comes back `truncated` with the `next_start` to go on from.",
            )
            .with_input_schema::<GetDiffArgs>(),
        };
        tool.with_annotations(ToolAnnotations::new().read_only(true).open_world(true))
    }

    /// The API's answer to this call, cut to size.
    ///
    /// # Errors
    ///
    /// `usage` for arguments that don't fit the schema; else what the API
    /// answers. A repo the token can't read is the same `not_found` as one
    /// that doesn't exist.
    pub async fn call(self, client: &Client, args: JsonObject) -> Result<Value> {
        match self {
            Tool::Whoami => {
                let args: WhoamiArgs = parse(args)?;
                page(client, client.url(&["whoami"])?, args.limit, args.cursor).await
            }
            Tool::ListRepos => {
                let args: ListReposArgs = parse(args)?;
                let mut url = client.url(&["repos"])?;
                append_query(&mut url, &[("namespace", args.namespace.as_deref())]);
                page(client, url, args.limit, args.cursor).await
            }
            Tool::GetRepo => {
                let args: GetRepoArgs = parse(args)?;
                let mut body = client.get(repo_url(client, &args.repo, &[]).await?).await?;
                cut::fields(&mut body);
                Ok(body)
            }
            Tool::GetTree => {
                let args: GetTreeArgs = parse(args)?;
                let mut url = repo_url(client, &args.repo, &["tree"]).await?;
                append_query(
                    &mut url,
                    &[("path", args.path.as_deref()), ("rev", args.rev.as_deref())],
                );
                page(client, url, args.limit, args.cursor).await
            }
            Tool::GetBlob => blob(client, parse(args)?).await,
            Tool::SearchCode => {
                let args: SearchCodeArgs = parse(args)?;
                let mut url = repo_url(client, &args.repo, &["search"]).await?;
                append_query(
                    &mut url,
                    &[
                        ("q", Some(&args.query)),
                        ("path", args.path.as_deref()),
                        ("rev", args.rev.as_deref()),
                        ("ignore_case", args.ignore_case.unwrap_or_default().then_some("true")),
                    ],
                );
                page(client, url, args.limit, args.cursor).await
            }
            Tool::Search => {
                let args: SearchArgs = parse(args)?;
                let repo = match &args.repo {
                    Some(name) => Some(repo_uid(client, &repo_name(name)?).await?),
                    None => None,
                };
                let kind = match args.kind {
                    SearchKind::Repos => "repos",
                    SearchKind::Commits => "commits",
                };
                let mut url = client.url(&["search"])?;
                append_query(
                    &mut url,
                    &[
                        ("type", Some(kind)),
                        ("q", Some(&args.query)),
                        ("repo", repo.as_deref()),
                        ("namespace", args.namespace.as_deref()),
                    ],
                );
                page(client, url, args.limit, args.cursor).await
            }
            Tool::ListCommits => {
                let args: ListCommitsArgs = parse(args)?;
                let mut url = repo_url(client, &args.repo, &["commits"]).await?;
                append_query(
                    &mut url,
                    &[
                        ("path", args.path.as_deref()),
                        ("rev", args.rev.as_deref()),
                        ("since", args.since.as_deref()),
                    ],
                );
                page(client, url, args.limit, args.cursor).await
            }
            Tool::GetDiff => diff(client, parse(args)?).await,
        }
    }
}

async fn blob(client: &Client, args: GetBlobArgs) -> Result<Value> {
    let start = args.start.unwrap_or(1);
    let lines = if args.end.is_some() {
        cut::MAX_LINES
    } else {
        cut::DEFAULT_LINES
    };
    let last = start.saturating_add(u64::from(lines) - 1);
    let end = args.end.map_or(last, |end| end.min(last));
    let mut url = repo_url(client, &args.repo, &["blob"]).await?;
    append_query(
        &mut url,
        &[
            ("path", Some(&args.path)),
            ("rev", args.rev.as_deref()),
            ("start", Some(&start.to_string())),
            ("end", Some(&end.to_string())),
        ],
    );
    let mut body = client.get(url).await?;
    cut::blob(&mut body, end, args.end);
    Ok(body)
}

async fn diff(client: &Client, args: GetDiffArgs) -> Result<Value> {
    let start = args.start.unwrap_or(1);
    let lines = args.lines.unwrap_or(cut::DEFAULT_LINES);
    if start == 0 {
        return Err(Error::usage("`start` counts from 1"));
    }
    if !(1..=cut::MAX_LINES).contains(&lines) {
        return Err(Error::usage(format!("`lines` must be from 1 to {}", cut::MAX_LINES)));
    }
    let mut url = repo_url(client, &args.repo, &["diff"]).await?;
    append_query(
        &mut url,
        &[
            ("base", Some(&args.base)),
            ("rev", args.rev.as_deref()),
            ("path", args.path.as_deref()),
        ],
    );
    let mut body = client.get(url).await?;
    if !cut::diff(&mut body, start, lines) {
        return Err(Error::usage("`start` is past the end of the patch"));
    }
    Ok(body)
}

fn parse<T: DeserializeOwned>(args: JsonObject) -> Result<T> {
    serde_json::from_value(Value::Object(args)).map_err(|e| Error::usage(format!("invalid arguments: {e}")))
}

/// One page of the listing at `url`, its long strings cut.
async fn page(client: &Client, mut url: Url, limit: Option<u32>, cursor: Option<String>) -> Result<Value> {
    let limit = limit.unwrap_or(DEFAULT_ITEMS);
    if !(1..=MAX_ITEMS).contains(&limit) {
        return Err(Error::usage(format!("`limit` must be from 1 to {MAX_ITEMS}")));
    }
    append_query(
        &mut url,
        &[("limit", Some(&limit.to_string())), ("cursor", cursor.as_deref())],
    );
    let mut body = client.get(url).await?;
    // Only the items: a cut cursor would not open.
    if let Some(items) = body.get_mut("items") {
        cut::fields(items);
    }
    Ok(body)
}

fn repo_name(raw: &str) -> Result<RepoName> {
    raw.parse().map_err(|e: String| Error::usage(e))
}

async fn repo_uid(client: &Client, repo: &RepoName) -> Result<String> {
    client.repo_uid(repo).await.map_err(|e| {
        if e.is_not_found() {
            e.with_hint("check the name (namespace/name); list_repos shows the repos this token can read")
        } else {
            e
        }
    })
}

async fn repo_url(client: &Client, repo: &str, segments: &[&str]) -> Result<Url> {
    let uid = repo_uid(client, &repo_name(repo)?).await?;
    let mut path = vec!["repos", uid.as_str()];
    path.extend_from_slice(segments);
    client.url(&path)
}
