use super::{CURSOR, LIMIT, PAGE_QUERY, REV};
use crate::api::limits::MAX_COMMIT_BODY_BYTES;
use crate::api::routes::Access::{Held, Repo};
use crate::api::routes::Kind::{Count, Flag, Rev, Text, TreePath};
use crate::api::routes::{Answer, Body, Op, Param, Route};
use crate::api::{code, repos};
use crate::auth::entities::Permission::{Developer, Maintainer, Owner, Reporter};

const REPOS_QUERY: &[Param] = &[
    Param::optional(
        "namespace",
        Text,
        "Only the repos directly under this username or group path.",
    ),
    Param::optional(
        "full_name",
        Text,
        "Only the repo of this `namespace/name`: how a client finds a name's uid.",
    ),
    LIMIT,
    CURSOR,
];
const TREE_QUERY: &[Param] = &[
    REV,
    Param::optional("path", TreePath, "The directory to list; the root when absent."),
    LIMIT,
    CURSOR,
];
const BLOB_QUERY: &[Param] = &[
    REV,
    Param::required("path", TreePath, "The file to read, from the repo root."),
    Param::optional("start", Count, "The first line to answer, 1-based; 1 when absent."),
    Param::optional(
        "end",
        Count,
        "The last line to answer, inclusive; the end of the file when absent.",
    ),
];
const COMMITS_QUERY: &[Param] = &[
    REV,
    Param::optional("since", Rev, "Leave out the commits reachable from this one."),
    Param::optional("path", TreePath, "Only the commits that touch this path."),
    LIMIT,
    CURSOR,
];
const DIFF_QUERY: &[Param] = &[
    REV,
    Param::required("base", Rev, "The revision to compare `rev` against."),
    Param::optional("path", TreePath, "Only the changes under this path."),
];
const SEARCH_QUERY: &[Param] = &[
    REV,
    Param::required(
        "q",
        Text,
        "The text to find, as a fixed string; at most 255 bytes, not starting with `-`.",
    ),
    Param::optional("path", TreePath, "Only the files under this path."),
    Param::optional("ignore_case", Flag, "Match without regard to case."),
    LIMIT,
    CURSOR,
];

pub(super) fn repo_routes() -> Vec<Route> {
    vec![
        Route::new(
            "/repos",
            "repo",
            vec![
                Op::get(
                    "list_repos",
                    repos::list,
                    Answer::json("RepoPage").moved_as("RepoMoved"),
                )
                .doc(
                    "List the repos the token names",
                    "One page of the repos the token names and may read, in uid order. Repos gone or no \
                     longer readable are left out, so a page can hold fewer than `limit` items and still \
                     have a `next_cursor`. A `full_name` the repo had before a move redirects a token that may \
                     read the repo to its present name; for any other token it matches nothing.",
                )
                .needs(Held("contents:read"))
                .query(REPOS_QUERY),
                Op::post("create_repo", repos::create, Answer::json("Repo").created())
                    .doc(
                        "Create an empty repo",
                        "In the token owner's own namespace or a group they own, where the token's `create_in` \
                         reaches. A token whose `create_in` is `instance` creates in any namespace, \
                         and only while its owner is an instance admin. The token gets nothing on the repo, not \
                         even to read it, unless it is in a group or namespace the token already reaches: one \
                         whose `adds_created` is true adds it with `POST /_api/v1/tokens/self/repos`, by the uid \
                         this answers. Past the instance's limit of repos per account, `forbidden`.",
                    )
                    .needs(Held("repo:create"))
                    .body(Body::Json("RepoCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}",
            "repo",
            vec![
                Op::get("get_repo", repos::view, Answer::json("Repo").etag())
                    .doc(
                        "View a repo",
                        "The repo, with an `ETag` that `If-Match` on its `PATCH` takes back.",
                    )
                    .needs(Repo("contents:read", Reporter)),
                Op::patch("update_repo", repos::update, Answer::json("Repo").etag())
                    .doc(
                        "Edit a repo's settings",
                        "The fields given, the rest left as they are. A token closes a repo and never opens one: \
                         another visibility than `private`, or taking the repo out of the archive, is \
                         `forbidden` and done in its settings on the web. A change landing between this request's \
                         read and its write is `edit_conflict`, never overwritten.",
                    )
                    .needs(Repo("settings:write", Maintainer))
                    .body(Body::Json("RepoUpdate"))
                    .if_match(),
            ],
        ),
        Route::new(
            "/repos/{uid}/forks",
            "repo.forks",
            vec![
                Op::post("fork_repo", repos::fork, Answer::json("Repo").created())
                    .doc(
                        "Fork a repo",
                        "Into the owner's namespace or a group they own. Needs read on the source and the \
                         `contents:read` permission too; the fork is added to the token as a create's repo is. \
                         Past the namespace's storage quota or the instance's limit of repos per account, `forbidden`.",
                    )
                    .needs(Repo("fork:write", Reporter))
                    .body(Body::Json("RepoFork")),
            ],
        ),
    ]
}

const UPDATE_RULES: &str = "The fields given, in one write, the rest left as they are; a list takes the place of the \
whole one. Loosening what guards a push or a merge is `forbidden` unless the token's ceiling on the repo is owner and its \
owner may push to the protected branches, as the owner of the repo or of its group: leaving a name out of `protected_branches`, `protected_tags`, `require_signed_commits` or \
`required_reviewers`, or taking off or raising `lfs_max_blob_size`. \
Each branch, tag or reviewer added has to be one: a branch or tag the repo has, an account that may read its code. \
An archived repo takes it too. A change landing between this request's read and its write is `edit_conflict`, never \
overwritten. A token confined to paths in the repo can't.";

const SET_DEFAULT_BRANCH: &str = "The branch a clone checks out and the web UI opens on. It has to be a branch the \
repo has; an archived repo keeps the one it has (`forbidden`). It takes what loosening a rule does, a token whose \
ceiling on the repo is owner, of the owner of the repo or of its group: a grant on the repo alone isn't enough. A token confined to paths in the repo can't.";

pub(super) fn rules_routes() -> Vec<Route> {
    let maintains = Repo("rules:write", Maintainer);
    vec![
        Route::new(
            "/repos/{uid}/rules",
            "repo.rules",
            vec![
                Op::get("get_rules", repos::view_rules, Answer::json("Rules").etag())
                    .doc(
                        "View a repo's rules",
                        "Its topics, whether it is a template, its LFS limit, and its protected branches and tags, \
                         required signatures and required reviewers, with an `ETag` that `If-Match` on its `PATCH` \
                         takes back. A token confined to paths in the repo can't.",
                    )
                    .needs(maintains),
                Op::patch("update_rules", repos::update_rules, Answer::json("Rules").etag())
                    .doc("Change a repo's rules", UPDATE_RULES)
                    .needs(maintains)
                    .body(Body::Json("RulesUpdate"))
                    .if_match(),
            ],
        ),
        Route::new(
            "/repos/{uid}/default-branch",
            "repo.default_branch",
            vec![
                Op::patch(
                    "set_default_branch",
                    repos::set_default_branch,
                    Answer::json("DefaultBranch"),
                )
                .doc("Change a repo's default branch", SET_DEFAULT_BRANCH)
                .needs(Repo("rules:write", Owner))
                .body(Body::Json("DefaultBranchUpdate")),
            ],
        ),
    ]
}

const ADD_MEMBER: &str = "Gives a user access to the repo by itself, or another role to one who was given it. No \
token gives a role above `developer`, or changes whoever is a `maintainer` or an `owner` of the repo, by a group \
included: that is `forbidden`, and an owner does it in the repo's settings on the web. An archived repo takes it \
too. A token confined to paths in the repo can't.";

const REMOVE_MEMBER: &str = "Takes away what the user was given on the repo, and answers it. What a group or their \
default gives them stays, so a user who would then be more than `developer` is `forbidden`, as is whoever is a \
`maintainer` or an `owner` already.";

pub(super) fn member_routes() -> Vec<Route> {
    let writes = Repo("members:write", Maintainer);
    vec![
        Route::new(
            "/repos/{uid}/members",
            "repo.members",
            vec![
                Op::get("list_repo_members", repos::list_members, Answer::json("RepoMemberPage"))
                    .doc(
                        "List a repo's members",
                        "Whoever was given access to the repo by itself, by username. Whoever reaches it by its \
                         namespace, a group or their default isn't among them. A token confined to paths in the repo \
                         can't.",
                    )
                    .needs(Repo("members:read", Maintainer))
                    .query(PAGE_QUERY),
                Op::post("add_repo_member", repos::add_member, Answer::json("RepoMember"))
                    .doc("Give a user access to a repo", ADD_MEMBER)
                    .needs(writes)
                    .body(Body::Json("RepoMemberAdd")),
            ],
        ),
        Route::new(
            "/repos/{uid}/members/{user_uid}",
            "repo.member",
            vec![
                Op::patch("update_repo_member", repos::update_member, Answer::json("RepoMember"))
                    .doc(
                        "Change a repo member's role",
                        "As giving it; a user who wasn't given access to the repo is `not_found`.",
                    )
                    .needs(writes)
                    .body(Body::Json("RepoMemberUpdate")),
                Op::delete("remove_repo_member", repos::remove_member, Answer::json("RepoMember"))
                    .doc("Remove a repo's member", REMOVE_MEMBER)
                    .needs(writes),
            ],
        ),
    ]
}

pub(super) fn webhook_routes() -> Vec<Route> {
    vec![
        Route::new(
            "/repos/{uid}/webhooks",
            "repo.webhooks",
            vec![
                Op::get("list_webhooks", repos::list_webhooks, Answer::json("WebhookPage"))
                    .doc(
                        "List a repo's webhooks",
                        "Oldest first. Of where each goes only the host is told, and its secret never is. No token \
                         creates or changes one: a maintainer does it in the repo's settings on the web. A token \
                         confined to paths in the repo can't.",
                    )
                    .needs(Repo("webhooks:read", Maintainer))
                    .query(PAGE_QUERY),
            ],
        ),
        Route::new(
            "/repos/{uid}/webhooks/{webhook_id}",
            "repo.webhook",
            vec![
                Op::delete("delete_webhook", repos::delete_webhook, Answer::json("Webhook"))
                    .doc(
                        "Delete a webhook",
                        "Answers the webhook as it was. What is waiting to be delivered to it goes too. An archived \
                         repo takes it too. A token confined to paths in the repo can't.",
                    )
                    .needs(Repo("webhooks:write", Maintainer))
                    .warns(),
            ],
        ),
    ]
}

const COMMIT_DOC: &str = "One commit of `changes` on top of `base_sha`, moved onto `branch` the way a git push \
moves it: the same compare-and-swap, quota, `require_signed_commits` and `lfs_max_blob_size` checks, and a \
`push` webhook event. Never on the default branch or a protected one, whatever the token's permission: \
those answer `forbidden` and take changes through a merge request. `base_sha` is the branch's head the \
caller read (`stale_head` once the branch moved), or with `create_branch` the commit the new branch starts \
at. The commit's author is the token's owner, its committer the instance, which signs it. At most 100 \
changes, 1 MiB per file and 8 MiB per request; every path must be inside the token's paths. A dry run \
checks the changes against the tree and answers the tree it would commit, with `sha` `null`.";

pub(super) fn code_routes() -> Vec<Route> {
    let read = Repo("contents:read", Reporter);
    vec![
        Route::new(
            "/repos/{uid}/tree",
            "repo.tree",
            vec![
                Op::get("get_tree", code::tree, Answer::json("Tree"))
                    .doc(
                        "List a directory",
                        "One page of the directory at `path`, in git's order.",
                    )
                    .needs(read)
                    .query(TREE_QUERY),
            ],
        ),
        Route::new(
            "/repos/{uid}/blob",
            "repo.blob",
            vec![
                Op::get("get_blob", code::blob, Answer::json("Blob"))
                    .doc(
                        "Read a file",
                        "The text of the file at `path`, or lines `start` to `end` of it, cut on a line \
                         boundary at the byte cap and flagged `truncated`; ask again from `end_line + 1`. A \
                         binary file answers its facts with no `content`.",
                    )
                    .needs(read)
                    .query(BLOB_QUERY),
            ],
        ),
        Route::new(
            "/repos/{uid}/commits",
            "repo.commits",
            vec![
                Op::get("list_commits", code::commits, Answer::json("Commits"))
                    .doc(
                        "List commits",
                        "One page of the commits reachable from `rev` and not from `since`, newest first. On \
                         a repo over `[api] path_required_above_mib`, `path` is required.",
                    )
                    .needs(read)
                    .query(COMMITS_QUERY),
                Op::post("create_commit", code::commit, Answer::json("Commit").created())
                    .doc("Commit file changes to a branch", COMMIT_DOC)
                    .needs(Repo("contents:write", Developer))
                    .body(Body::Json("CommitCreate"))
                    .body_limit(MAX_COMMIT_BODY_BYTES),
            ],
        ),
        Route::new(
            "/repos/{uid}/diff",
            "repo.diff",
            vec![
                Op::get("get_diff", code::diff, Answer::json("Diff"))
                    .doc(
                        "Compare two revisions",
                        "What changed from the tree of `base` to the tree of `rev`, without rename detection; \
                         `truncated` when over the caps.",
                    )
                    .needs(read)
                    .query(DIFF_QUERY),
            ],
        ),
        Route::new(
            "/repos/{uid}/search",
            "repo.search",
            vec![
                Op::get("search_code", code::search, Answer::json("Search"))
                    .doc(
                        "Search a repo's text",
                        "One page of the lines of text files under `path` holding `q`, in path then line \
                         order. On a repo over `[api] path_required_above_mib`, `path` is required.",
                    )
                    .needs(read)
                    .query(SEARCH_QUERY),
            ],
        ),
    ]
}
