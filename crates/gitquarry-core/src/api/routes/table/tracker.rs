use super::{CURSOR, LIMIT, PAGE_QUERY};
use crate::api::routes::Access::Tracker;
use crate::api::routes::Kind::{OneOf, Text};
use crate::api::routes::{Answer, Body, Op, Param, Route};
use crate::api::tracker;
use crate::auth::entities::ApiScope::{TrackerRead, TrackerWrite};
use crate::auth::entities::Permission::{Developer, Reporter};

const ISSUES_QUERY: &[Param] = &[
    Param::optional(
        "q",
        Text,
        "The issue search syntax, at most 512 bytes and 16 terms: `is:open|closed`, `label:` (each must match), \
         `no:label`, `assignee:` (`me` is the token's owner, `none` nobody), `milestone:` (number, title or \
         `none`), `author:` (`me` too), `sort:created-desc|created-asc|updated-desc`, and free words matched in \
         the title or body ignoring ASCII case. Quote a value with spaces: `label:\"good first\"`.",
    ),
    Param::optional(
        "status",
        OneOf(&["open", "closed", "all"]),
        "`open` when absent; an `is:` in `q` takes its place.",
    ),
    LIMIT,
    CURSOR,
];

const ISSUE_WRITE: &str = "Acts as the token's owner, who the tracker records as having made the change; no \
request field names another one.";

pub(super) fn tracker_routes() -> Vec<Route> {
    let read = Tracker(TrackerRead, Reporter);
    let write = Tracker(TrackerWrite, Developer);
    vec![
        Route::new(
            "/repos/{uid}/tracker",
            "tracker",
            vec![
                Op::get("get_tracker", tracker::status, Answer::json("Tracker"))
                    .doc(
                        "The repo's issue tracker",
                        "That the instance's issue tracker answers, and what this token may do on the repo's \
                         issues, milestones and board. `tracker:*` scopes cap the tracker on their own: \
                         `repo:*` ones don't reach it, and it doesn't need them.",
                    )
                    .needs(read),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues",
            "issue",
            vec![
                Op::get("list_issues", tracker::list, Answer::json("IssuePage"))
                    .doc(
                        "List issues",
                        "One page of the repo's issues matching `q`, newest first unless `q` sorts \
                         otherwise. Pages are cut by position, so an issue filed or changed between two pages \
                         can shift where the next one starts.",
                    )
                    .needs(read)
                    .query(ISSUES_QUERY),
                Op::post("create_issue", tracker::create, Answer::json("Issue").created())
                    .doc("File an issue", ISSUE_WRITE)
                    .needs(write)
                    .body(Body::Json("IssueCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}",
            "issue",
            vec![
                Op::get("get_issue", tracker::view, Answer::json("Issue").etag())
                    .doc(
                        "View an issue",
                        "Its `ETag` is the tracker's version of it, which `If-Match` on its `PATCH` takes back.",
                    )
                    .needs(read),
                Op::patch("update_issue", tracker::edit, Answer::json("Issue").etag())
                    .doc(
                        "Edit an issue",
                        "The fields given, the rest left as stored. The write always holds to a version: the \
                         one `If-Match` names, or else the one the request read; once the issue has moved past \
                         it, the answer is `edit_conflict` (409) and nothing is written. `precondition_failed` \
                         is only for a tag this server never issued.",
                    )
                    .needs(write)
                    .body(Body::Json("IssueUpdate"))
                    .if_match(),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/close",
            "issue.close",
            vec![
                Op::post("close_issue", tracker::close, Answer::json("Issue").etag())
                    .doc("Close an issue", ISSUE_WRITE)
                    .needs(write),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/reopen",
            "issue.reopen",
            vec![
                Op::post("reopen_issue", tracker::reopen, Answer::json("Issue").etag())
                    .doc("Reopen an issue", ISSUE_WRITE)
                    .needs(write),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/comments",
            "issue.comments",
            vec![
                Op::get(
                    "list_issue_comments",
                    tracker::list_comments,
                    Answer::json("IssueCommentPage"),
                )
                .doc(
                    "List an issue's comments",
                    "Oldest first. Each carries the `etag` that `If-Match` on its `PATCH` takes.",
                )
                .needs(read)
                .query(PAGE_QUERY),
                Op::post(
                    "comment_issue",
                    tracker::add_comment,
                    Answer::json("IssueComment").created(),
                )
                .doc(
                    "Comment on an issue",
                    "As the token's owner. The answer's `id` is `null`: the tracker doesn't tell it, and \
                     listing the comments does.",
                )
                .needs(write)
                .body(Body::Json("IssueCommentCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/comments/{comment_id}",
            "issue.comment",
            vec![
                Op::patch(
                    "update_issue_comment",
                    tracker::edit_comment,
                    Answer::json("IssueComment").etag(),
                )
                .doc(
                    "Edit a comment",
                    "Only its author may, a developer included: anyone else's is `forbidden`. With `If-Match`, \
                     only while it is the version that tag names, else `edit_conflict` (409).",
                )
                .needs(write)
                .body(Body::Json("IssueCommentCreate"))
                .if_match(),
                Op::delete(
                    "delete_issue_comment",
                    tracker::delete_comment,
                    Answer::json("IssueComment"),
                )
                .doc(
                    "Delete a comment",
                    "Its author's, or anyone's: every token that may write here is a developer of the repo, \
                         as the web UI's moderators are. Answers the comment as it was.",
                )
                .needs(write),
            ],
        ),
    ]
}
