use super::{CURSOR, LIMIT, PAGE_QUERY};
use crate::api::merges;
use crate::api::routes::Access::{Repo, Tracker};
use crate::api::routes::Kind::{OneOf, Text, TreePath};
use crate::api::routes::{Answer, Body, Op, Param, Route};
use crate::auth::entities::Permission::{Developer, Reporter};

const MERGES_QUERY: &[Param] = &[
    Param::optional(
        "status",
        OneOf(&["open", "closed", "all"]),
        "`closed` lists closed and merged ones; `open` when absent.",
    ),
    Param::optional(
        "q",
        Text,
        "Only those whose title or description contains this, ignoring ASCII case.",
    ),
    LIMIT,
    CURSOR,
];

const DIFF_QUERY: &[Param] = &[Param::optional("path", TreePath, "Only the changes under this path.")];

const MERGE_REQUEST_WRITE: &str = "Needs `merge_requests:write` with a ceiling of developer or more on the repo. Editing, \
closing, reopening and flipping the draft flag of someone else's merge request also need developer from the \
token's owner; the author only needs to read the repo. The view's `can_manage` says which applies.";

pub(super) fn merge_routes() -> Vec<Route> {
    let read = Repo("merge_requests:read", Reporter);
    let write = Repo("merge_requests:write", Reporter);
    vec![
        Route::new(
            "/repos/{uid}/merges",
            "merge_request",
            vec![
                Op::get("list_merge_requests", merges::list, Answer::json("MergeRequestPage"))
                    .doc(
                        "List merge requests",
                        "One page of the repo's merge requests, newest first.",
                    )
                    .needs(read)
                    .query(MERGES_QUERY),
                Op::post(
                    "create_merge_request",
                    merges::create,
                    Answer::json("MergeRequest").created(),
                )
                .doc(
                    "Open a merge request",
                    "From `source_branch` of this repo, or of a fork of it named by `source_repo`, into \
                         `target_branch`. Needs `merge_requests:write` on the repo and read for the token's owner.",
                )
                .needs(write)
                .body(Body::Json("MergeRequestCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}",
            "merge_request",
            vec![
                Op::get(
                    "get_merge_request",
                    merges::view,
                    Answer::json("MergeRequestView").etag(),
                )
                .doc(
                    "View a merge request",
                    "With its reviews, comments, source head and, while open, whether it would merge \
                         cleanly. The `ETag` covers the source head. `comments` and `reviews.items` hold the oldest \
                         that fit in the answer; when that is fewer than `comments_total` or `reviews_total`, list \
                         them all with `list_merge_request_comments` or `list_merge_request_reviews`.",
                )
                .needs(read),
                manage(
                    Op::patch("update_merge_request", merges::edit, Answer::json("MergeRequest")),
                    "Edit a merge request",
                )
                .body(Body::Json("MergeRequestUpdate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}/comments",
            "merge_request.comments",
            vec![
                Op::get(
                    "list_merge_request_comments",
                    merges::comments,
                    Answer::json("CommentPage"),
                )
                .doc(
                    "List a merge request's comments",
                    "Oldest first. A page of long comments can hold fewer than `limit` and still have a \
                         `next_cursor`.",
                )
                .needs(read)
                .query(PAGE_QUERY),
                Op::post(
                    "comment_merge_request",
                    merges::comment,
                    Answer::json("Comment").created(),
                )
                .doc(
                    "Comment on a merge request",
                    "On the thread, or on one diff line with `anchor`. Needs `merge_requests:write` on the repo and \
                         read for the token's owner.",
                )
                .needs(write)
                .body(Body::Json("CommentCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}/issues",
            "merge_request.issues",
            vec![
                Op::get(
                    "list_merge_request_issues",
                    merges::issues,
                    Answer::json("MergeRequestIssues"),
                )
                .doc(
                    "List a merge request's issues",
                    "Those linked to it by hand and those its title or description closes with `closes #N`, \
                         lowest number first and whole, with which ones merging it closes. Needs `merge_requests:read` too.",
                )
                .needs(Tracker("issues:read", Reporter)),
                Op::post(
                    "edit_merge_request_issues",
                    merges::edit_issues,
                    Answer::json("MergeRequestIssues"),
                )
                .doc(
                    "Link a merge request to issues",
                    "Links it to the issues in `add`, each with whether merging closes it, and takes away the \
                         links to those in `remove`; the rest stay. What a link says stands above `closes #N`. \
                         Answers its issues afterwards. `invalid_state` once merged. Needs `merge_requests:write` too, and \
                         to be its author or have developer from the token's owner.",
                )
                .needs(Tracker("issues:write", Reporter))
                .body(Body::Json("MergeRequestIssuesUpdate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}/diff",
            "merge_request.diff",
            vec![
                Op::get("get_merge_request_diff", merges::diff, Answer::json("Diff"))
                    .doc(
                        "Compare a merge request",
                        "What it changes: from `base`, the merge base of the target and source branches, to \
                         `revision`, the source's head, on a fork too. Once merged, what landed. `not_found` when \
                         the source is gone and nothing was merged, or the branches share no commit. \
                         `truncated` when over the caps.",
                    )
                    .needs(read)
                    .query(DIFF_QUERY),
            ],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}/reviews",
            "merge_request.reviews",
            vec![
                Op::get(
                    "list_merge_request_reviews",
                    merges::reviews,
                    Answer::json("ReviewPage"),
                )
                .doc(
                    "List a merge request's reviews",
                    "Oldest first. A page of long reviews can hold fewer than `limit` and still have a \
                         `next_cursor`.",
                )
                .needs(read)
                .query(PAGE_QUERY),
                Op::post("review_merge_request", merges::review, Answer::json("Review").created())
                    .doc(
                        "Review a merge request",
                        "Bound to `head_sha`, the source head the view answered: a review of any other head \
                         is `stale_head`. Needs `merge_requests:write` on the repo and read for the token's owner.",
                    )
                    .needs(write)
                    .body(Body::Json("ReviewCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}/merge",
            "merge_request.merge",
            vec![
                Op::post("merge_merge_request", merges::merge, Answer::json("MergeResult"))
                    .doc(
                        "Merge a merge request",
                        "Lands it on its target branch through the web UI's gates. Needs developer from the \
                         token and its owner both, the author included; `merge_requests:write` does not merge, and \
                         `merge_requests:read` is needed too. A conflict is `merge_conflict` with \
                         nothing written; a dry run runs every gate and the conflict probe. With `If-Match`, \
                         only while the source head is the one read.",
                    )
                    .needs(Repo("merge:write", Developer))
                    .body(Body::Json("MergeOptions"))
                    .if_match(),
            ],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}/close",
            "merge_request.close",
            vec![manage(
                Op::post("close_merge_request", merges::close, Answer::json("MergeRequest")),
                "Close a merge request",
            )],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}/reopen",
            "merge_request.reopen",
            vec![manage(
                Op::post("reopen_merge_request", merges::reopen, Answer::json("MergeRequest")),
                "Reopen a closed merge request",
            )],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}/ready",
            "merge_request.ready",
            vec![manage(
                Op::post("mark_merge_request_ready", merges::ready, Answer::json("MergeRequest")),
                "Mark a draft ready for merging",
            )],
        ),
        Route::new(
            "/repos/{uid}/merges/{number}/draft",
            "merge_request.draft",
            vec![manage(
                Op::post("mark_merge_request_draft", merges::draft, Answer::json("MergeRequest")),
                "Mark a merge request as a draft",
            )],
        ),
    ]
}

/// A change to one merge request that its author, or a developer, may make.
fn manage(op: Op, summary: &'static str) -> Op {
    op.doc(summary, MERGE_REQUEST_WRITE)
        .needs(Repo("merge_requests:write", Reporter))
        .if_match()
}
