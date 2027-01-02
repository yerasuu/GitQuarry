//! The tools that write, offered only under `--allow-write`. Kept apart from
//! [`super::tools::Tool`] so that a read-only server has none to list or call.
//! There is no tool to merge, review, close or delete: those stay a person's.

use super::cut;
use super::repos::Repos;
use super::tools::{Areas, parse};
use crate::cli::WriteArgs;
use crate::client::Client;
use crate::error::{Error, Result};
use reqwest::{Method, Url};
use rmcp::model::{self, JsonObject, RequestId, ToolAnnotations};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::hash::BuildHasher;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// How the API's hints name the routes a tool stands for, with the repo's uid
/// written `{uid}`, and what to call here instead. The longer of two that
/// start alike goes first.
const ROUTES: [(&str, &str); 9] = [
    (
        "`GET /_api/v1/repos/{uid}/commits?rev=<branch>&limit=1`",
        "`revision` of list_commits with `rev` set to the branch and `limit` 1",
    ),
    ("`GET /_api/v1/repos/{uid}/commits`", "list_commits"),
    ("`GET /_api/v1/repos/{uid}/tree`", "get_tree"),
    ("`POST /_api/v1/repos/{uid}/merges`", "create_merge_request"),
    ("`GET /_api/v1/repos/{uid}/merges`", "list_merge_requests"),
    ("`GET /_api/v1/repos/{uid}/issues`", "list_issues"),
    (
        "`GET /_api/v1/repos/{uid}/issues/{number}/questions`",
        "list_issue_questions",
    ),
    ("`GET /_api/v1/repos?full_name=namespace/name`", "get_repo"),
    ("`GET /_api/v1/whoami`", "whoami"),
];

#[derive(Debug, Clone, Copy)]
pub enum WriteTool {
    CreateCommit,
    CreateMergeRequest,
    CommentMergeRequest,
    CreateIssue,
    CommentIssue,
    SetIssueParent,
    AskIssueQuestion,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
enum ChangeKind {
    Put,
    Delete,
    Move,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
struct Change {
    /// `put` writes the whole file, `delete` removes it, `move` takes it from
    /// `from` to a free `path`
    op: ChangeKind,
    /// File, from the repo root; in one change only
    path: String,
    /// For `put`: the file's whole new text, not a patch
    content: Option<String>,
    /// For `put`, instead of `content`: the bytes of a binary file, in base64
    content_base64: Option<String>,
    /// For `move`: where the file is now
    from: Option<String>,
    /// For `put` and `move`: whether the file is executable (default: as it is)
    executable: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateCommitArgs {
    /// The repo, as namespace/name
    repo: String,
    /// The branch to commit to, without refs/heads/; the default branch and
    /// protected ones are refused
    branch: String,
    /// The full sha of the branch's head you based the change on, as a read of
    /// it answered in `revision`; with `create_branch`, the commit to start at
    base_sha: String,
    /// Make `branch`, which must not exist yet (default false)
    create_branch: Option<bool>,
    /// The commit message
    message: String,
    /// At most 100; 1 MiB per file
    #[schemars(length(min = 1, max = 100))]
    changes: Vec<Change>,
    /// Check the call and answer what it would do, writing nothing (default false)
    dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateMergeRequestArgs {
    /// The repo to merge into, as namespace/name
    repo: String,
    /// The branch with the changes
    source_branch: String,
    /// The branch to merge into
    target_branch: String,
    /// The fork `source_branch` is in, as namespace/name (default: `repo`)
    source_repo: Option<String>,
    /// Default: the subject of the source branch's last commit
    title: Option<String>,
    /// Markdown. Default: the body of the source branch's last commit
    description: Option<String>,
    /// Check the call and answer what it would do, writing nothing (default false)
    dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateIssueArgs {
    /// The repo, as namespace/name
    repo: String,
    title: String,
    /// Markdown (default: empty)
    body: Option<String>,
    /// One of the ids list_issue_kinds answers (default: none)
    kind: Option<String>,
    /// The number of the issue to file it under, in the same repo (default: none)
    #[schemars(range(min = 1))]
    parent: Option<u64>,
    /// Check the call and answer what it would do, writing nothing (default false)
    dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CommentArgs {
    /// The repo, as namespace/name
    repo: String,
    /// The number of the merge request or issue
    #[schemars(range(min = 1))]
    number: u64,
    /// The comment, in Markdown
    body: String,
    /// Check the call and answer what it would do, writing nothing (default false)
    dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetIssueParentArgs {
    /// The repo, as namespace/name
    repo: String,
    /// The number of the issue to move
    #[schemars(range(min = 1))]
    number: u64,
    /// The number of the issue to put it under, in the same repo; 0 takes it
    /// out from under the one it has
    parent: u64,
    /// Check the call and answer what it would do, writing nothing (default false)
    dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AskIssueQuestionArgs {
    /// The repo, as namespace/name
    repo: String,
    /// The number of the issue
    #[schemars(range(min = 1))]
    number: u64,
    /// The username of the one person asked
    to: String,
    /// The question, in Markdown
    body: String,
    /// Check the call and answer what it would do, writing nothing (default false)
    dry_run: Option<bool>,
}

impl WriteTool {
    /// In the order `tools/list` answers them, after the reading ones.
    pub const ALL: [WriteTool; 7] = [
        WriteTool::CreateCommit,
        WriteTool::CreateMergeRequest,
        WriteTool::CommentMergeRequest,
        WriteTool::CreateIssue,
        WriteTool::CommentIssue,
        WriteTool::SetIssueParent,
        WriteTool::AskIssueQuestion,
    ];

    pub fn name(self) -> &'static str {
        match self {
            WriteTool::CreateCommit => "create_commit",
            WriteTool::CreateMergeRequest => "create_merge_request",
            WriteTool::CommentMergeRequest => "comment_merge_request",
            WriteTool::CreateIssue => "create_issue",
            WriteTool::CommentIssue => "comment_issue",
            WriteTool::SetIssueParent => "set_issue_parent",
            WriteTool::AskIssueQuestion => "ask_issue_question",
        }
    }

    /// Whether a token that writes `writes` can use the tool.
    pub fn is_usable(self, writes: Areas) -> bool {
        match self {
            WriteTool::CreateCommit => writes.contents,
            WriteTool::CreateMergeRequest | WriteTool::CommentMergeRequest => writes.merge_requests,
            WriteTool::CreateIssue
            | WriteTool::CommentIssue
            | WriteTool::SetIssueParent
            | WriteTool::AskIssueQuestion => writes.issues,
        }
    }

    pub fn definition(self) -> model::Tool {
        let tool = |description: &'static str| model::Tool::new(self.name(), description, JsonObject::new());
        let tool = match self {
            WriteTool::CreateCommit => tool(
                "Commit file changes to a branch of a repo, as the token's owner. `put` and `delete` replace what the branch holds. Never to the default branch or a protected one: commit to another branch (`create_branch` makes it), then create_merge_request. `stale_head` means the branch moved since `base_sha`: read it again and redo the change. Everyone who can read the repo sees the commit.",
            )
            .with_input_schema::<CreateCommitArgs>(),
            WriteTool::CreateMergeRequest => tool(
                "Open a merge request, as the token's owner, for a person to review and merge: no tool here merges. Everyone who can read the repo sees it.",
            )
            .with_input_schema::<CreateMergeRequestArgs>(),
            WriteTool::CommentMergeRequest => tool(
                "Comment on a merge request, as the token's owner. Everyone who can read the repo sees the comment, and no tool here can edit or delete it.",
            )
            .with_input_schema::<CommentArgs>(),
            WriteTool::CreateIssue => tool(
                "File an issue in a repo, as the token's owner. Everyone who can read the repo sees it, and no tool here can edit its text, close or delete it: look for an existing one with list_issues first. With `parent` it is filed under that issue, whose kind needs a higher level than `kind`: see list_issue_kinds.",
            )
            .with_input_schema::<CreateIssueArgs>(),
            WriteTool::CommentIssue => tool(
                "Comment on an issue, as the token's owner. Everyone who can read the repo sees the comment, and no tool here can edit or delete it.",
            )
            .with_input_schema::<CommentArgs>(),
            WriteTool::SetIssueParent => tool(
                "Put an issue under another one of the same repo, in place of the parent it has, as the token's owner; nothing else of it changes. The parent's kind needs a higher level than the issue's: see list_issue_kinds, and `kind` and `parent` in get_issue.",
            )
            .with_input_schema::<SetIssueParentArgs>(),
            WriteTool::AskIssueQuestion => tool(
                "Ask one person a question on an issue, as the token's owner; their answer is theirs to give, and no tool here answers or withdraws it. Everyone who can read the issue sees it. Look for one already open with list_issue_questions first.",
            )
            .with_input_schema::<AskIssueQuestionArgs>(),
        };
        let replaces = matches!(self, WriteTool::CreateCommit | WriteTool::SetIssueParent);
        tool.with_annotations(
            ToolAnnotations::new()
                .read_only(false)
                .destructive(replaces)
                .idempotent(false)
                .open_world(true),
        )
    }

    /// The API's answer to this call, its long strings cut, with `dry_run`
    /// true when nothing was written. `id` is the MCP request's, for
    /// [`Keys::cancelled`].
    ///
    /// # Errors
    ///
    /// `usage` for arguments that don't fit the schema; else what the API
    /// answers, its hint naming tools instead of routes.
    pub async fn call(
        self,
        client: &Client,
        repos: &Repos,
        keys: &Keys,
        id: &RequestId,
        args: JsonObject,
    ) -> Result<Value> {
        // A write must not land in the repo that had the name a moment ago.
        repos.forget(&args);
        let method = match self {
            WriteTool::SetIssueParent => Method::PATCH,
            WriteTool::CreateCommit
            | WriteTool::CreateMergeRequest
            | WriteTool::CommentMergeRequest
            | WriteTool::CreateIssue
            | WriteTool::CommentIssue
            | WriteTool::AskIssueQuestion => Method::POST,
        };
        let (url, body, dry_run) = match self {
            WriteTool::CreateCommit => {
                let args: CreateCommitArgs = parse(args)?;
                let body = json!({
                    "branch": args.branch,
                    "base_sha": args.base_sha,
                    "message": args.message,
                    "create_branch": args.create_branch.unwrap_or_default(),
                    "changes": args.changes,
                });
                (repos.url(client, &args.repo, &["commits"]).await?, body, args.dry_run)
            }
            WriteTool::CreateMergeRequest => {
                let args: CreateMergeRequestArgs = parse(args)?;
                let source_repo = match &args.source_repo {
                    Some(name) => Some(repos.uid(client, name).await?),
                    None => None,
                };
                let body = json!({
                    "source_repo": source_repo,
                    "source_branch": args.source_branch,
                    "target_branch": args.target_branch,
                    "title": args.title,
                    "description": args.description,
                });
                (repos.url(client, &args.repo, &["merges"]).await?, body, args.dry_run)
            }
            WriteTool::CommentMergeRequest => {
                let args: CommentArgs = parse(args)?;
                let path = ["merges", &args.number.to_string(), "comments"];
                let url = repos.url(client, &args.repo, &path).await?;
                (url, json!({ "body": args.body }), args.dry_run)
            }
            WriteTool::CreateIssue => {
                let args: CreateIssueArgs = parse(args)?;
                let mut body = json!({ "title": args.title, "body": args.body.unwrap_or_default() });
                // Only when given: a server older than `parent` refuses it even as null.
                if let Some(kind) = args.kind {
                    body["kind"] = json!(kind);
                }
                if let Some(parent) = args.parent {
                    body["parent"] = json!(parent);
                }
                (repos.issues_url(client, &args.repo, &[]).await?, body, args.dry_run)
            }
            WriteTool::CommentIssue => {
                let args: CommentArgs = parse(args)?;
                let url = repos
                    .issues_url(client, &args.repo, &[&args.number.to_string(), "comments"])
                    .await?;
                (url, json!({ "body": args.body }), args.dry_run)
            }
            WriteTool::SetIssueParent => {
                let args: SetIssueParentArgs = parse(args)?;
                let url = repos
                    .issues_url(client, &args.repo, &[&args.number.to_string()])
                    .await?;
                let parent = (args.parent != 0).then_some(args.parent);
                (url, json!({ "parent": parent }), args.dry_run)
            }
            WriteTool::AskIssueQuestion => {
                let args: AskIssueQuestionArgs = parse(args)?;
                let url = repos
                    .issues_url(client, &args.repo, &[&args.number.to_string(), "questions"])
                    .await?;
                (url, json!({ "to": args.to, "body": args.body }), args.dry_run)
            }
        };
        let write = WriteArgs {
            dry_run: dry_run.unwrap_or_default(),
            idempotency_key: None,
        };
        send(client, keys, id, (method, url), &body, write).await
    }
}

/// How many answered writes can still be cancelled: far more than a client
/// has in flight at once.
const ANSWERED_KEPT: usize = 64;

/// The `Idempotency-Key` of each write whose answer the client is not known to
/// have, so that repeating a call whose answer was lost, or that was cancelled,
/// gets the first one's answer instead of writing twice. Forgotten once
/// answered: the same call after that is a new write.
#[derive(Default)]
pub struct Keys {
    hasher: RandomState,
    state: Mutex<KeysState>,
}

#[derive(Default)]
struct KeysState {
    /// By a hash of the request, since a commit's body can be megabytes.
    open: HashMap<u64, String>,
    /// The latest writes answered, oldest first.
    answered: VecDeque<Answered>,
}

struct Answered {
    id: RequestId,
    request: u64,
    key: String,
}

impl Keys {
    fn state(&self) -> MutexGuard<'_, KeysState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn answered(&self, id: &RequestId, request: u64) {
        let mut state = self.state();
        let Some(key) = state.open.remove(&request) else {
            return;
        };
        if state.answered.len() == ANSWERED_KEPT {
            state.answered.pop_front();
        }
        state.answered.push_back(Answered {
            id: id.clone(),
            request,
            key,
        });
    }

    /// Takes back that the write of the MCP request `id` was answered: a
    /// client drops an answer that crosses its cancellation, so its user may
    /// well repeat the call. Does nothing for a call that wasn't answered,
    /// whose key is still kept.
    pub fn cancelled(&self, id: &RequestId) {
        let mut state = self.state();
        if let Some(at) = state.answered.iter().rposition(|answered| answered.id == *id)
            && let Some(Answered { request, key, .. }) = state.answered.remove(at)
        {
            state.open.entry(request).or_insert(key);
        }
    }
}

/// Makes the write under the key [`Keys`] has for it, whatever `write` names.
async fn send(
    client: &Client,
    keys: &Keys,
    id: &RequestId,
    (method, url): (Method, Url),
    body: &Value,
    write: WriteArgs,
) -> Result<Value> {
    let request = keys.hasher.hash_one((url.as_str(), body.to_string()));
    let key = keys
        .state()
        .open
        .entry(request)
        .or_insert_with(|| format!("gq-mcp-{:032x}", rand::random::<u128>()))
        .clone();
    let write = WriteArgs {
        idempotency_key: Some(key),
        ..write
    };
    let uid = url
        .path_segments()
        .and_then(|path| path.skip_while(|segment| *segment != "repos").nth(1))
        .unwrap_or_default();
    let mut answer = client
        .write_retried(method, &url, body, &write)
        .await
        .map_err(|e| explained(e, uid))?;
    if !write.dry_run {
        keys.answered(id, request);
    }
    cut::fields(&mut answer);
    answer["dry_run"] = json!(write.dry_run);
    Ok(answer)
}

/// The hint for a write whose answer is not known, its key still in [`Keys`].
pub const REPEAT: &str =
    "the write may have been made: repeat this call unchanged, which gets its answer and never writes it twice";

fn explained(error: Error, uid: &str) -> Error {
    if error.is_answer_lost() {
        return error.with_hint(REPEAT);
    }
    let failed = error.is_server_failure();
    error.map_hint(|hint| {
        let mut hint = if uid.is_empty() {
            hint
        } else {
            hint.replace(uid, "{uid}")
        };
        for (route, tool) in ROUTES {
            hint = hint.replace(route, tool);
        }
        if !failed {
            return hint;
        }
        // Before the server's hint, whose length has no bound: a long one is cut at the end.
        let advice = "the write may have been made all the same: read it back before calling again";
        if hint.is_empty() {
            advice.to_string()
        } else {
            format!("{advice}; {hint}")
        }
    })
}
