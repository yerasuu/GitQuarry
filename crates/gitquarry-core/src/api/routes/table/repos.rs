use super::{CURSOR, LIMIT, REV};
use crate::api::routes::Access::{Repo, Scope};
use crate::api::routes::Kind::{Count, Flag, Rev, Text, TreePath};
use crate::api::routes::{Answer, Body, Op, Param, Route};
use crate::api::{code, repos};
use crate::auth::entities::ApiScope::{RepoAdmin, RepoRead, RepoWrite};
use crate::auth::entities::Permission::{Maintainer, Reporter};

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
                Op::get("list_repos", repos::list, Answer::json("RepoPage"))
                    .doc(
                        "List the repos the token names",
                        "One page of the repos the token names and may read, in uid order. Repos gone or no \
                         longer readable are left out, so a page can hold fewer than `limit` items and still \
                         have a `next_cursor`.",
                    )
                    .needs(Scope(RepoRead))
                    .query(REPOS_QUERY),
                Op::post("create_repo", repos::create, Answer::json("Repo").created())
                    .doc(
                        "Create an empty repo",
                        "Needs `repo:admin` and a token owner who is an instance admin. The repo is not added \
                         to the token's scope: `POST /_api/v1/tokens/self/repos` adds it by the uid this answers.",
                    )
                    .needs(Scope(RepoAdmin))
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
                    .needs(Repo(RepoRead, Reporter)),
                Op::patch("update_repo", repos::update, Answer::json("Repo").etag())
                    .doc(
                        "Edit a repo's settings",
                        "The fields given, the rest left as they are. A change landing between this request's \
                         read and its write is `edit_conflict`, never overwritten.",
                    )
                    .needs(Repo(RepoAdmin, Maintainer))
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
                         `repo:write` scope; the fork is added to the token as a create's repo is.",
                    )
                    .needs(Repo(RepoWrite, Reporter))
                    .body(Body::Json("RepoFork")),
            ],
        ),
    ]
}

pub(super) fn code_routes() -> Vec<Route> {
    let read = Repo(RepoRead, Reporter);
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
