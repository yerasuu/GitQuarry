//! The tools that read: what each is called and takes, and the `/_api/v1`
//! read it makes. An argument struct is both the parser and the published schema, so
//! the two can't disagree; its doc comments are what the model reads.

use super::cut;
use super::repos::Repos;
use crate::client::{Client, append_query};
use crate::error::{Error, Result};
use crate::paging;
use reqwest::Url;
use rmcp::model::{self, JsonObject, ToolAnnotations};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Items in one page when the call names no `limit`; the API's own default
/// is 50.
const DEFAULT_ITEMS: u32 = 20;
pub const MAX_ITEMS: u32 = 100;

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
    ListMergeRequests,
    GetMergeRequest,
    GetMergeRequestDiff,
    ListIssues,
    GetIssue,
    ListIssueComments,
    ListIssueKinds,
    ListIssueQuestions,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WhoamiArgs {
    /// Repos per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `repos.next_cursor` of the previous page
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
    Merges,
    Commits,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
enum Status {
    Open,
    Closed,
    All,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Closed => "closed",
            Status::All => "all",
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    /// The text to find: a fixed string ignoring case, not a pattern
    query: String,
    /// `repos` matches name, description and topics; `merges` finds merge
    /// requests by title, description or number; `commits` matches subjects
    #[serde(rename = "type")]
    kind: SearchKind,
    /// Only for `merges`: `closed` finds closed and merged ones (default open)
    status: Option<Status>,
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

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListMergeRequestsArgs {
    /// The repo, as namespace/name
    repo: String,
    /// `closed` lists closed and merged ones (default open)
    status: Option<Status>,
    /// Only those whose title or description contains this text, ignoring case
    query: Option<String>,
    /// Items per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `next_cursor` of the previous page
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetMergeRequestArgs {
    /// The repo, as namespace/name
    repo: String,
    /// The merge request's number
    #[schemars(range(min = 1))]
    number: u64,
    /// First line of the description to answer, from 1 (default 1)
    #[schemars(range(min = 1))]
    start: Option<u64>,
    /// Lines of the description to answer (default 400)
    #[schemars(range(min = 1, max = 2000))]
    lines: Option<u32>,
    /// First comment to answer, from 1, the oldest (default 1)
    #[schemars(range(min = 1))]
    comments_start: Option<u64>,
    /// First review to answer, from 1, the oldest (default 1)
    #[schemars(range(min = 1))]
    reviews_start: Option<u64>,
    /// Comments to answer, and as many reviews (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetMergeRequestDiffArgs {
    /// The repo, as namespace/name
    repo: String,
    /// The merge request's number
    #[schemars(range(min = 1))]
    number: u64,
    /// Only this file or directory
    path: Option<String>,
    /// First line of the patch to answer, from 1 (default 1)
    #[schemars(range(min = 1))]
    start: Option<u64>,
    /// Lines of the patch to answer (default 400)
    #[schemars(range(min = 1, max = 2000))]
    lines: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListIssuesArgs {
    /// The repo, as namespace/name
    repo: String,
    /// Which to list (default open); an `is:` in `query` takes its place
    status: Option<Status>,
    /// Words to find in the title or body, and filters: `is:open`, `label:bug`,
    /// `no:label`, `assignee:NAME`, `author:NAME`, `milestone:NUMBER`,
    /// `sort:created-desc`, `sort:created-asc`, `sort:updated-desc`. Quote a
    /// value with spaces: `label:"good first"`
    query: Option<String>,
    /// Items per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `next_cursor` of the previous page
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetIssueArgs {
    /// The repo, as namespace/name
    repo: String,
    /// The issue's number
    #[schemars(range(min = 1))]
    number: u64,
    /// First line of the body to answer, from 1 (default 1)
    #[schemars(range(min = 1))]
    start: Option<u64>,
    /// Lines of the body to answer (default 400)
    #[schemars(range(min = 1, max = 2000))]
    lines: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListIssueCommentsArgs {
    /// The repo, as namespace/name
    repo: String,
    /// The issue's number
    #[schemars(range(min = 1))]
    number: u64,
    /// Items per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `next_cursor` of the previous page
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListIssueKindsArgs {
    /// The repo, as namespace/name
    repo: String,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
enum QuestionState {
    Open,
    Answered,
    Withdrawn,
    All,
}

impl QuestionState {
    fn as_str(self) -> &'static str {
        match self {
            QuestionState::Open => "open",
            QuestionState::Answered => "answered",
            QuestionState::Withdrawn => "withdrawn",
            QuestionState::All => "all",
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListIssueQuestionsArgs {
    /// The repo, as namespace/name
    repo: String,
    /// Only those on this issue (default: on every issue)
    #[schemars(range(min = 1))]
    number: Option<u64>,
    /// Only those put to the token's owner (default false)
    mine: Option<bool>,
    /// Which to list (default all)
    state: Option<QuestionState>,
    /// Items per page (default 20)
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
    /// `next_cursor` of the previous page
    cursor: Option<String>,
}

/// What a token's permissions let it read, or write.
#[derive(Debug, Clone, Copy)]
pub struct Areas {
    pub contents: bool,
    /// Never without reading `contents`, which finding a repo by name takes.
    pub merge_requests: bool,
    pub issues: bool,
}

impl Tool {
    /// In the order `tools/list` answers, which must stay the same between
    /// calls: clients cache the list and models are prompted with it.
    pub const ALL: [Tool; 17] = [
        Tool::Whoami,
        Tool::ListRepos,
        Tool::GetRepo,
        Tool::GetTree,
        Tool::GetBlob,
        Tool::SearchCode,
        Tool::Search,
        Tool::ListCommits,
        Tool::GetDiff,
        Tool::ListMergeRequests,
        Tool::GetMergeRequest,
        Tool::GetMergeRequestDiff,
        Tool::ListIssues,
        Tool::GetIssue,
        Tool::ListIssueComments,
        Tool::ListIssueKinds,
        Tool::ListIssueQuestions,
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
            Tool::ListMergeRequests => "list_merge_requests",
            Tool::GetMergeRequest => "get_merge_request",
            Tool::GetMergeRequestDiff => "get_merge_request_diff",
            Tool::ListIssues => "list_issues",
            Tool::GetIssue => "get_issue",
            Tool::ListIssueComments => "list_issue_comments",
            Tool::ListIssueKinds => "list_issue_kinds",
            Tool::ListIssueQuestions => "list_issue_questions",
        }
    }

    /// Whether a token that reads `reads` can use the tool. The API keeps the
    /// areas apart: `contents` doesn't reach issues, nor `issues` code.
    pub fn is_usable(self, reads: Areas) -> bool {
        match self {
            Tool::Whoami => true,
            Tool::ListIssues
            | Tool::GetIssue
            | Tool::ListIssueComments
            | Tool::ListIssueKinds
            | Tool::ListIssueQuestions => reads.issues,
            Tool::ListRepos
            | Tool::GetRepo
            | Tool::GetTree
            | Tool::GetBlob
            | Tool::SearchCode
            | Tool::Search
            | Tool::ListCommits
            | Tool::GetDiff => reads.contents,
            Tool::ListMergeRequests | Tool::GetMergeRequest | Tool::GetMergeRequestDiff => reads.merge_requests,
        }
    }

    pub fn definition(self) -> model::Tool {
        let tool = |description: &'static str| model::Tool::new(self.name(), description, JsonObject::new());
        let tool = match self {
            Tool::Whoami => tool(
                "Show whose token this is, what it may do and its expiry, and the repos it names with the permission and paths it has on each.",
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
                "Find repos, merge requests, or commits by subject, across the repos this token can read. A page can be short, even empty, and still have a `next_cursor`. For file contents use search_code.",
            )
            .with_input_schema::<SearchArgs>(),
            Tool::ListCommits => tool("List a repo's commits, newest first.").with_input_schema::<ListCommitsArgs>(),
            Tool::GetDiff => tool(
                "Show what changed between two revisions of a repo: the files, and a unified patch. A long patch comes back `truncated` with the `next_start` to go on from.",
            )
            .with_input_schema::<GetDiffArgs>(),
            Tool::ListMergeRequests => tool(
                "List a repo's merge requests, newest first. A long description is cut: get_merge_request reads it whole.",
            )
            .with_input_schema::<ListMergeRequestsArgs>(),
            Tool::GetMergeRequest => tool(
                "Show one merge request: description, branches, `head_sha`, conflicts, reviews and comments. Its patch is in get_merge_request_diff. `note` says how to go on when something is left out.",
            )
            .with_input_schema::<GetMergeRequestArgs>(),
            Tool::GetMergeRequestDiff => tool(
                "Show what a merge request changes, from a fork too: the files, and a unified patch from the merge base (`base`) to the source's head (`revision`), or what landed once merged. A long patch comes back `truncated` with the `next_start` to go on from.",
            )
            .with_input_schema::<GetMergeRequestDiffArgs>(),
            Tool::ListIssues => tool(
                "List a repo's issues, newest first. A long body is cut: get_issue reads it whole.",
            )
            .with_input_schema::<ListIssuesArgs>(),
            Tool::GetIssue => tool(
                "Show one issue: body, status, labels, assignees, milestone, relations, and the time spent on it and estimated, in minutes. A long body comes back `truncated` with the `next_start` to go on from. Its comments are in list_issue_comments.",
            )
            .with_input_schema::<GetIssueArgs>(),
            Tool::ListIssueComments => tool(
                "List an issue's comments, oldest first. `truncated` means some were cut to fit: a smaller `limit` shows more of each.",
            )
            .with_input_schema::<ListIssueCommentsArgs>(),
            Tool::ListIssueKinds => tool(
                "List the kinds a repo's issues may have, each with its `level`, 1 the highest: an issue may only sit under one whose kind has a lower `level` number. A null `level`, or no kind, nests anywhere.",
            )
            .with_input_schema::<ListIssueKindsArgs>(),
            Tool::ListIssueQuestions => tool(
                "List the questions put to people on a repo's issues, each with its answer once given: on one issue oldest first, across them newest first. A page can be short, even empty, and still have a `next_cursor`. `truncated` means some texts were cut to fit: a smaller `limit` shows more of each. Only the person asked answers, and not through this server.",
            )
            .with_input_schema::<ListIssueQuestionsArgs>(),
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
    pub async fn call(self, client: &Client, repos: &Repos, args: JsonObject) -> Result<Value> {
        let reused = repos.would_reuse(&args);
        match self.read(client, repos, args.clone()).await {
            // The name may have gone to another repo since it was looked up.
            Err(e) if reused && e.is_not_found() => {
                repos.forget(&args);
                self.read(client, repos, args).await
            }
            answer => answer,
        }
    }

    async fn read(self, client: &Client, repos: &Repos, args: JsonObject) -> Result<Value> {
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
                let mut body = client.get(repos.url(client, &args.repo, &[]).await?).await?;
                cut::fields(&mut body);
                Ok(body)
            }
            Tool::GetTree => {
                let args: GetTreeArgs = parse(args)?;
                let mut url = repos.url(client, &args.repo, &["tree"]).await?;
                append_query(
                    &mut url,
                    &[("path", args.path.as_deref()), ("rev", args.rev.as_deref())],
                );
                page(client, url, args.limit, args.cursor).await
            }
            Tool::GetBlob => blob(client, repos, parse(args)?).await,
            Tool::SearchCode => {
                let args: SearchCodeArgs = parse(args)?;
                let mut url = repos.url(client, &args.repo, &["search"]).await?;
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
                    Some(name) => Some(repos.uid(client, name).await?),
                    None => None,
                };
                let kind = match args.kind {
                    SearchKind::Repos => "repos",
                    SearchKind::Merges => "merges",
                    SearchKind::Commits => "commits",
                };
                let mut url = client.url(&["search"])?;
                append_query(
                    &mut url,
                    &[
                        ("type", Some(kind)),
                        ("q", Some(&args.query)),
                        ("status", args.status.map(Status::as_str)),
                        ("repo", repo.as_deref()),
                        ("namespace", args.namespace.as_deref()),
                    ],
                );
                page(client, url, args.limit, args.cursor).await
            }
            Tool::ListCommits => {
                let args: ListCommitsArgs = parse(args)?;
                let mut url = repos.url(client, &args.repo, &["commits"]).await?;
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
            Tool::GetDiff => diff(client, repos, parse(args)?).await,
            Tool::ListMergeRequests => {
                let args: ListMergeRequestsArgs = parse(args)?;
                let mut url = repos.url(client, &args.repo, &["merges"]).await?;
                append_query(
                    &mut url,
                    &[
                        ("status", args.status.map(Status::as_str)),
                        ("q", args.query.as_deref()),
                    ],
                );
                page(client, url, args.limit, args.cursor).await
            }
            Tool::GetMergeRequest => merge_request(client, repos, parse(args)?).await,
            Tool::GetMergeRequestDiff => {
                let args: GetMergeRequestDiffArgs = parse(args)?;
                let (start, lines) = lines_from(args.start, args.lines)?;
                let path = ["merges", &args.number.to_string(), "diff"];
                let mut url = repos.url(client, &args.repo, &path).await?;
                append_query(&mut url, &[("path", args.path.as_deref())]);
                let again = "; from the first line if `revision` or `base` is another by then";
                cut_diff(client.get(url).await?, start, lines, again)
            }
            Tool::ListIssues => {
                let args: ListIssuesArgs = parse(args)?;
                let mut url = repos.issues_url(client, &args.repo, &[]).await?;
                append_query(
                    &mut url,
                    &[
                        ("status", args.status.map(Status::as_str)),
                        ("q", args.query.as_deref()),
                    ],
                );
                page(client, url, args.limit, args.cursor).await
            }
            Tool::GetIssue => {
                let args: GetIssueArgs = parse(args)?;
                let (start, lines) = lines_from(args.start, args.lines)?;
                let mut url = repos
                    .issues_url(client, &args.repo, &[&args.number.to_string()])
                    .await?;
                append_query(&mut url, &[("time", Some("true"))]);
                let mut body = client.get(url).await?;
                if !cut::issue(&mut body, start, lines) {
                    return Err(Error::usage("`start` is past the end of the body"));
                }
                Ok(body)
            }
            Tool::ListIssueComments => {
                let args: ListIssueCommentsArgs = parse(args)?;
                let url = repos
                    .issues_url(client, &args.repo, &[&args.number.to_string(), "comments"])
                    .await?;
                let mut body = whole_page(client, url, args.limit, args.cursor).await?;
                cut::comments(&mut body);
                Ok(body)
            }
            Tool::ListIssueKinds => {
                let args: ListIssueKindsArgs = parse(args)?;
                let url = repos.issues_url(client, &args.repo, &["kinds"]).await?;
                let mut body = client.get(url).await?;
                cut::fields(&mut body);
                Ok(body)
            }
            Tool::ListIssueQuestions => {
                let args: ListIssueQuestionsArgs = parse(args)?;
                let number = args.number.map(|number| number.to_string());
                let mut url = match &number {
                    Some(number) => repos.issues_url(client, &args.repo, &[number, "questions"]).await?,
                    None => repos.url(client, &args.repo, &["questions"]).await?,
                };
                append_query(
                    &mut url,
                    &[
                        ("state", args.state.map(QuestionState::as_str)),
                        ("to", args.mine.unwrap_or_default().then_some("me")),
                    ],
                );
                let mut body = whole_page(client, url, args.limit, args.cursor).await?;
                cut::questions(&mut body);
                Ok(body)
            }
        }
    }
}

async fn blob(client: &Client, repos: &Repos, args: GetBlobArgs) -> Result<Value> {
    let start = args.start.unwrap_or(1);
    let lines = if args.end.is_some() {
        cut::MAX_LINES
    } else {
        cut::DEFAULT_LINES
    };
    let last = start.saturating_add(u64::from(lines) - 1);
    let end = args.end.map_or(last, |end| end.min(last));
    let mut url = repos.url(client, &args.repo, &["blob"]).await?;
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

async fn diff(client: &Client, repos: &Repos, args: GetDiffArgs) -> Result<Value> {
    let (start, lines) = lines_from(args.start, args.lines)?;
    let mut url = repos.url(client, &args.repo, &["diff"]).await?;
    append_query(
        &mut url,
        &[
            ("base", Some(&args.base)),
            ("rev", args.rev.as_deref()),
            ("path", args.path.as_deref()),
        ],
    );
    cut_diff(client.get(url).await?, start, lines, " and rev set to `revision`")
}

/// `again` as [`cut::diff`] takes it.
fn cut_diff(mut body: Value, start: u64, lines: u32, again: &str) -> Result<Value> {
    if !cut::diff(&mut body, start, lines, again) {
        return Err(Error::usage("`start` is past the end of the patch"));
    }
    Ok(body)
}

async fn merge_request(client: &Client, repos: &Repos, args: GetMergeRequestArgs) -> Result<Value> {
    let (start, lines) = lines_from(args.start, args.lines)?;
    let part = cut::MergeRequestPart {
        start,
        lines,
        comments_start: from_one("comments_start", args.comments_start)?,
        reviews_start: from_one("reviews_start", args.reviews_start)?,
        limit: item_limit(args.limit)?,
    };
    let url = repos
        .url(client, &args.repo, &["merges", &args.number.to_string()])
        .await?;
    let mut body = client.get(url.clone()).await?;
    paging::whole_threads(client, &url, &mut body).await?;
    if !cut::merge_request(&mut body, &part) {
        return Err(Error::usage("`start` is past the end of the description"));
    }
    Ok(body)
}

fn from_one(name: &str, start: Option<u64>) -> Result<u64> {
    match start.unwrap_or(1) {
        0 => Err(Error::usage(format!("`{name}` counts from 1"))),
        start => Ok(start),
    }
}

/// The `start` and `lines` of a text to answer.
fn lines_from(start: Option<u64>, lines: Option<u32>) -> Result<(u64, u32)> {
    let start = from_one("start", start)?;
    let lines = lines.unwrap_or(cut::DEFAULT_LINES);
    if !(1..=cut::MAX_LINES).contains(&lines) {
        return Err(Error::usage(format!("`lines` must be from 1 to {}", cut::MAX_LINES)));
    }
    Ok((start, lines))
}

fn item_limit(limit: Option<u32>) -> Result<u32> {
    let limit = limit.unwrap_or(DEFAULT_ITEMS);
    if !(1..=MAX_ITEMS).contains(&limit) {
        return Err(Error::usage(format!("`limit` must be from 1 to {MAX_ITEMS}")));
    }
    Ok(limit)
}

pub fn parse<T: DeserializeOwned>(args: JsonObject) -> Result<T> {
    serde_json::from_value(Value::Object(args)).map_err(|e| Error::usage(format!("invalid arguments: {e}")))
}

/// One page of the listing at `url`, its long strings cut.
async fn page(client: &Client, url: Url, limit: Option<u32>, cursor: Option<String>) -> Result<Value> {
    let mut body = whole_page(client, url, limit, cursor).await?;
    // Only the items: a cut cursor would not open.
    if let Some(items) = body.get_mut("items") {
        cut::fields(items);
    }
    Ok(body)
}

/// One page of the listing at `url` as the API answers it, nothing cut.
pub async fn whole_page(client: &Client, mut url: Url, limit: Option<u32>, cursor: Option<String>) -> Result<Value> {
    let limit = item_limit(limit)?;
    append_query(
        &mut url,
        &[("limit", Some(&limit.to_string())), ("cursor", cursor.as_deref())],
    );
    client.get(url).await
}
