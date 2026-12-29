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

const MILESTONES_QUERY: &[Param] = &[
    Param::optional("status", OneOf(&["open", "closed", "all"]), "`open` when absent."),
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
            "/repos/{uid}/issues/kinds",
            "issue.kinds",
            vec![
                Op::get("list_issue_kinds", tracker::kinds, Answer::json("IssueKinds"))
                    .doc(
                        "List the repo's issue kinds",
                        "The kinds an issue may have, each with the level that decides what it may be the parent \
                         of: a child's kind needs a deeper level (a higher number) than its parent's, and levels \
                         may be skipped. An issue with no kind, or with one whose `level` is `null`, nests \
                         anywhere. The list is short, so it is one answer, not pages.",
                    )
                    .needs(read),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/batch",
            "issue.batch",
            vec![
                Op::post("batch_issues", tracker::batch, Answer::json("IssueBatch"))
                    .doc(
                        "Several issue writes in one request",
                        "Up to 100 operations, each `op` one of `create`, `edit`, `close`, `reopen` and `comment` \
                         with `number` (except `create`), `if_match` (only `edit`, the `ETag` its `If-Match` \
                         would take) and the body its own endpoint takes. They run in order as the token's \
                         owner, each validated, held to its version and audited as its own request would be; \
                         nothing is transactional: a failing operation gets its error as its result and never \
                         stops the others, and those that ran stay written. Each result, in the order of \
                         `operations`, holds the status, `ETag` and `Location` headers and the body its own \
                         request would have answered. With `dry_run` each operation is checked against the \
                         issues as the earlier ones would leave them, but one that a `create` would file has \
                         no number yet to be named by; an `Idempotency-Key` replays the whole answer. Each operation counts once more against the token's rate. A result \
                         that would take the answer past `[api] max_response_bytes` has its body left out and \
                         `body_omitted` set.",
                    )
                    .needs(write)
                    .body(Body::Json("IssueBatchRequest")),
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
                    "As the token's owner. The answer carries the `id` and the `etag` that editing it takes.",
                )
                .needs(write)
                .body(Body::Json("IssueCommentCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/timeline",
            "issue.timeline",
            vec![
                Op::get(
                    "get_issue_timeline",
                    tracker::timeline,
                    Answer::json("IssueTimelinePage"),
                )
                .doc(
                    "An issue's timeline",
                    "Comments and events (renames, labels, assignments, closes, links) merged oldest first. \
                         `partial` is true when the tracker left older events out.",
                )
                .needs(read)
                .query(PAGE_QUERY),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/related",
            "issue.related",
            vec![
                Op::get(
                    "list_related_issues",
                    tracker::list_related,
                    Answer::json("RelatedIssues"),
                )
                .doc(
                    "List the issues related to one",
                    "Lowest number first, whole: an issue has at most 50. A related issue is only a link both \
                     show; what blocks what is in the issue's own `blocks` and `blocked_by`.",
                )
                .needs(read),
                Op::post(
                    "edit_related_issues",
                    tracker::edit_related,
                    Answer::json("RelatedIssues"),
                )
                .doc(
                    "Relate an issue to others",
                    "Relates it to the issues in `add` and takes away the links to those in `remove`; the rest \
                     stay, and one already so is left alone. Answers the issues related to it afterwards. The \
                     issues are of the same repo, each named once.",
                )
                .needs(write)
                .body(Body::Json("RelatedIssuesUpdate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/merges",
            "issue.merges",
            vec![
                Op::get(
                    "list_issue_merge_requests",
                    tracker::list_merges,
                    Answer::json("IssueMergeRequests"),
                )
                .doc(
                    "List the merge requests linked to an issue",
                    "Newest first, whole: an issue has at most 50. One that only names the issue in its text is \
                     not listed. Needs `repo:read` on the whole repo too. The links are edited on the merge \
                     request.",
                )
                .needs(read),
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
        Route::new(
            "/repos/{uid}/milestones",
            "milestone",
            vec![
                Op::get(
                    "list_milestones",
                    tracker::list_milestones,
                    Answer::json("MilestonePage"),
                )
                .doc(
                    "List milestones",
                    "One page of the repo's milestones, the soonest due first and undated ones last. Pages \
                         are cut by position, so a milestone opened or changed between two pages can shift \
                         where the next one starts.",
                )
                .needs(read)
                .query(MILESTONES_QUERY),
                Op::post(
                    "create_milestone",
                    tracker::create_milestone,
                    Answer::json("Milestone").created(),
                )
                .doc(
                    "Open a milestone",
                    "Dates are `YYYY-MM-DD`; the start may not fall after the due date.",
                )
                .needs(write)
                .body(Body::Json("MilestoneCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/milestones/{number}",
            "milestone",
            vec![
                Op::get(
                    "get_milestone",
                    tracker::view_milestone,
                    Answer::json("Milestone").etag(),
                )
                .doc(
                    "View a milestone",
                    "Its `ETag` is the tracker's version of it, which `If-Match` on its `PATCH` takes back. \
                         It covers the title, description and dates only, not the issue counts.",
                )
                .needs(read),
                Op::patch(
                    "update_milestone",
                    tracker::edit_milestone,
                    Answer::json("Milestone").etag(),
                )
                .doc(
                    "Edit a milestone",
                    "The fields given, the rest left as stored. The write always holds to a version: the one \
                     `If-Match` names, or else the one the request read; once the milestone has moved past it, \
                     the answer is `edit_conflict` (409) and nothing is written. A milestone can't be deleted.",
                )
                .needs(write)
                .body(Body::Json("MilestoneUpdate"))
                .if_match(),
            ],
        ),
        Route::new(
            "/repos/{uid}/milestones/{number}/close",
            "milestone.close",
            vec![
                Op::post(
                    "close_milestone",
                    tracker::close_milestone,
                    Answer::json("Milestone").etag(),
                )
                .doc(
                    "Close a milestone",
                    "One that is already closed is `invalid_parameter`. Its issues stay as they are.",
                )
                .needs(write),
            ],
        ),
        Route::new(
            "/repos/{uid}/milestones/{number}/reopen",
            "milestone.reopen",
            vec![
                Op::post(
                    "reopen_milestone",
                    tracker::reopen_milestone,
                    Answer::json("Milestone").etag(),
                )
                .doc("Reopen a milestone", "One that is already open is `invalid_parameter`.")
                .needs(write),
            ],
        ),
        Route::new(
            "/repos/{uid}/board",
            "board",
            vec![
                Op::get("get_board", tracker::view_board, Answer::json("Board"))
                    .doc(
                        "View the board",
                        "The columns in order, each with its cards in order; a board never changed has To do, In \
                     progress, In review and Done. The board is bounded (16 columns, 200 cards), so it is one \
                     answer, not pages.",
                    )
                    .needs(read),
            ],
        ),
        Route::new(
            "/repos/{uid}/board/columns/{column}/cards",
            "board.cards",
            vec![
                Op::post("add_board_card", tracker::add_card, Answer::json("Board").created())
                    .doc(
                        "Put a card on the board",
                        "At the end of the column. An issue or merge request is on the board once; a note \
                         as often as written. A column bound to a workflow state moves an issue's state, \
                         recorded as the token's owner's. A merge request takes a token that can read the \
                         repo's merge requests, and is `forbidden` to any other whether or not it exists. \
                         Answers the board.",
                    )
                    .needs(write)
                    .body(Body::Json("BoardCardCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/board/cards/{card_id}/move",
            "board.card.move",
            vec![
                Op::post("move_board_card", tracker::move_card, Answer::json("Board"))
                    .doc(
                        "Move a card",
                        "To a column and position. Entering a column bound to a workflow state moves an \
                         issue's state, recorded as the token's owner's. Answers the board.",
                    )
                    .needs(write)
                    .body(Body::Json("BoardCardMove")),
            ],
        ),
        Route::new(
            "/repos/{uid}/board/cards/{card_id}",
            "board.card",
            vec![
                Op::delete("remove_board_card", tracker::remove_card, Answer::json("Board"))
                    .doc(
                        "Take a card off the board",
                        "The issue or merge request it showed is left as it is. Answers the board.",
                    )
                    .needs(write),
            ],
        ),
    ]
}
