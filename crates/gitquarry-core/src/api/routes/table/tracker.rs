use super::{CURSOR, LIMIT, PAGE_QUERY};
use crate::api::routes::Access::{AnyTracker, Repo, Tracker};
use crate::api::routes::Kind::{Flag, OneOf, Text};
use crate::api::routes::{Answer, Body, Op, Param, Route};
use crate::api::tracker;
use crate::auth::entities::Permission::{Developer, Maintainer, Reporter};

const ISSUES_QUERY: &[Param] = &[
    Param::optional(
        "q",
        Text,
        "The issue search syntax, at most 512 bytes and 16 terms: `is:open|closed`, `is:confidential`, `label:` (each must match), \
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

const TIME_QUERY: &[Param] = &[Param::optional(
    "time",
    Flag,
    "Add up the time logged too; its fields are `null` otherwise.",
)];

const QUESTIONS_QUERY: &[Param] = &[
    Param::optional(
        "state",
        OneOf(&["open", "answered", "withdrawn", "all"]),
        "`all` when absent.",
    ),
    Param::optional("to", OneOf(&["me"]), "Only those put to the token's owner."),
    LIMIT,
    CURSOR,
];

const NOTIFICATIONS_QUERY: &[Param] = &[
    Param::optional("unread", Flag, "Leave out what was read."),
    LIMIT,
    CURSOR,
];

const ISSUE_WRITE: &str = "Acts as the token's owner, who the tracker records as having made the change; no \
request field names another one.";

pub(super) fn tracker_routes() -> Vec<Route> {
    let read = Tracker("issues:read", Reporter);
    let write = Tracker("issues:write", Developer);
    vec![
        Route::new(
            "/repos/{uid}/tracker",
            "tracker",
            vec![
                Op::get("get_tracker", tracker::status, Answer::json("Tracker"))
                    .doc(
                        "The repo's issue tracker",
                        "That the instance's issue tracker answers, and what this token may do on the repo's \
                         issues, milestones and board. The `issues` permission is all the tracker \
                         asks for: no other reaches it, and it doesn't need them.",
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
                        "Its `ETag` is the tracker's version of it, which `If-Match` on its `PATCH` takes back. \
                         It doesn't cover the time logged.",
                    )
                    .needs(read)
                    .query(TIME_QUERY),
                Op::patch("update_issue", tracker::edit, Answer::json("Issue").etag())
                    .doc(
                        "Edit an issue",
                        "The fields given, the rest left as stored. The write always holds to a version: the \
                         one `If-Match` names, or else the one the request read; once the issue has moved past \
                         it, the answer is `edit_conflict` (409) and nothing is written. `precondition_failed` \
                         is only for a tag this server never issued. Making a confidential issue public takes \
                         `If-Match`, and is `edit_conflict` too if its comments, questions or timeline changed \
                         since that read.",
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
            "/repos/{uid}/issues/{number}/questions",
            "issue.questions",
            vec![
                Op::get(
                    "list_issue_questions",
                    tracker::list_questions,
                    Answer::json("IssueQuestionPage"),
                )
                .doc(
                    "List the questions on an issue",
                    "Oldest first. Each is put to one person, who has to answer it.",
                )
                .needs(read)
                .query(QUESTIONS_QUERY),
                Op::post(
                    "ask_issue_question",
                    tracker::ask_question,
                    Answer::json("IssueQuestion").created(),
                )
                .doc(
                    "Ask somebody a question on an issue",
                    "A developer, the issue's author and its assignees may, and nobody else (`forbidden`); for the \
                     author and the assignees reading the repo is enough, and so is a ceiling of `reporter` there. \
                     To a person with a role on the repo or the issue's author, who must already see the issue: \
                     asking gives no access, and anybody else, existing or not, is the same `invalid_parameter`. \
                     An issue has at most 20 open questions, and 500 in all (`limit_reached`). An open question doesn't keep \
                     the issue from being closed. On a locked issue only a developer asks. An archived repo refuses it \
                     (`forbidden`).",
                )
                .needs(Tracker("issues:write", Reporter))
                .body(Body::Json("IssueQuestionCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/questions/{question_id}/answer",
            "issue.question.answer",
            vec![
                Op::post(
                    "answer_issue_question",
                    tracker::answer_question,
                    Answer::json("IssueQuestion"),
                )
                .doc(
                    "Answer a question",
                    "Only the person asked may, a developer included: anyone else is `forbidden`. Reading the repo \
                     is enough, and so is a ceiling of `reporter` there. Only \
                     an open question takes an answer, and only one (`edit_conflict` otherwise). On a locked issue \
                     only a developer answers. An archived repo refuses it (`forbidden`).",
                )
                .needs(Tracker("issues:write", Reporter))
                .body(Body::Json("IssueQuestionAnswer")),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/questions/{question_id}/withdraw",
            "issue.question.withdraw",
            vec![
                Op::post(
                    "withdraw_issue_question",
                    tracker::withdraw_question,
                    Answer::json("IssueQuestion"),
                )
                .doc(
                    "Withdraw a question",
                    "Closes an open one without an answer; it stays listed with who withdrew it. Whoever asked it \
                     and a developer may, and nobody else (`forbidden`); for whoever asked, reading the repo is \
                     enough, and so is a ceiling of `reporter` there. An archived repo refuses it (`forbidden`).",
                )
                .needs(Tracker("issues:write", Reporter)),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/questions/{question_id}/reassign",
            "issue.question.reassign",
            vec![
                Op::post(
                    "reassign_issue_question",
                    tracker::reassign_question,
                    Answer::json("IssueQuestion"),
                )
                .doc(
                    "Pass a question on",
                    "Puts an open one to somebody else, who must be a person that could be asked. Only a developer \
                     may, whoever asked it. Only the audit log keeps who it was put to before. An archived repo refuses \
                     it (`forbidden`).",
                )
                .needs(write)
                .body(Body::Json("IssueQuestionReassign")),
            ],
        ),
        Route::new(
            "/repos/{uid}/questions",
            "questions",
            vec![
                Op::get(
                    "list_questions",
                    tracker::list_repo_questions,
                    Answer::json("IssueQuestionPage"),
                )
                .doc(
                    "List the questions on a repo's issues",
                    "Newest first, without those on an issue that the token doesn't see. A page looks at a bounded \
                     number of questions, so with a filter it may hold fewer than `limit`, or none, and still have \
                     a `next_cursor`.",
                )
                .needs(read)
                .query(QUESTIONS_QUERY),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/time",
            "issue.time",
            vec![
                Op::get("list_issue_time", tracker::list_time, Answer::json("IssueTimePage"))
                    .doc(
                        "The time of an issue",
                        "Its totals, to whoever sees the issue, and who logged what, in the order it was logged: to a \
                         developer every entry, and to anybody else only their own. Nothing but the total tells that there are others.",
                    )
                    .needs(read)
                    .query(PAGE_QUERY),
                Op::post(
                    "log_issue_time",
                    tracker::log_time,
                    Answer::json("IssueTimeEntry").created(),
                )
                .doc(
                    "Log time on an issue",
                    "The token's owner's own, never somebody else's. A developer and the issue's assignees may, and \
                     nobody else (`forbidden`); for an assignee reading the repo is enough, and so is a ceiling of \
                     `reporter` there. A closed or locked issue takes it. An issue has at most 1000 entries \
                     (`limit_reached`). An archived repo refuses it (`forbidden`).",
                )
                .needs(Tracker("issues:write", Reporter))
                .body(Body::Json("IssueTimeCreate")),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/time/{time_id}",
            "issue.time.entry",
            vec![
                Op::patch("update_issue_time", tracker::edit_time, Answer::json("IssueTimeEntry"))
                    .doc(
                        "Edit logged time",
                        "The fields given, the rest left as stored. Only whoever logged it may, unassigned since or \
                         not: a developer is `forbidden`, and to anybody else the entry is `not_found`. \
                         `edit_conflict` if it changed meanwhile. Reading the repo is enough, and so is a ceiling of \
                         `reporter` there. An archived repo refuses it (`forbidden`).",
                    )
                    .needs(Tracker("issues:write", Reporter))
                    .body(Body::Json("IssueTimeUpdate")),
                Op::delete("delete_issue_time", tracker::delete_time, Answer::json("IssueTimeEntry"))
                    .doc(
                        "Delete logged time",
                        "Whoever logged it may, and a developer, whose it was going into the audit log; to anybody \
                         else the entry is `not_found`. Answers it as it was. An archived repo refuses it \
                         (`forbidden`).",
                    )
                    .needs(Tracker("issues:write", Reporter)),
            ],
        ),
        Route::new(
            "/repos/{uid}/issues/{number}/subscription",
            "issue.subscription",
            vec![
                Op::get(
                    "get_issue_subscription",
                    tracker::view_subscription,
                    Answer::json("IssueSubscription"),
                )
                .doc(
                    "What you are told of an issue",
                    "The token's owner's own subscription; nothing tells who else has one.",
                )
                .needs(read),
                Op::patch(
                    "set_issue_subscription",
                    tracker::set_subscription,
                    Answer::json("IssueSubscription"),
                )
                .doc(
                    "Subscribe to an issue or mute it",
                    "For the token's owner, never somebody else. Reading the repo is enough, and so is a ceiling of \
                     `reporter` there. It gives access to nothing: whoever can't read the issue any more is told \
                     nothing of it. An issue takes at most 200 subscriptions and 1000 mutes (`limit_reached`). An \
                     archived repo refuses it (`forbidden`).",
                )
                .needs(Tracker("issues:write", Reporter))
                .body(Body::Json("IssueSubscriptionUpdate")),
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
                     not listed. Needs `merge_requests:read` on the whole repo too. The links are edited on the merge \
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
                         It covers the title, description and dates only, not the issue counts nor the time.",
                )
                .needs(read)
                .query(TIME_QUERY),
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
                     progress, To review and Done. The board is bounded (16 columns, 200 cards), so it is one \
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

const UPDATE_SETTINGS: &str = "The lists given, in one write, the rest left as they are; each takes the place of the \
whole one, so name what is to stay too. An `id` is what the issues hold, a `name` is free to change. A state, priority \
or kind that some issue has is never dropped, nor a state made to close issues or to stop closing them; without an \
issue tracker to ask, every one there is counts as held. That holds for confidential issues too, so `states`, \
`priorities` and `kinds` also take `issues:write` and `confidential_issues:write`, whether or not there are any \
(`forbidden`); `labels` don't. An empty `priorities` or `kinds` goes back to the defaults. An \
archived repo takes it too. A change landing between this request's read and its write is `edit_conflict`, never \
overwritten. A token confined to paths in the repo can't.";

const COLUMN_WRITE: &str = "An archived repo refuses it (`forbidden`). A column is addressed by its position, so send \
the `ETag` of the read in `If-Match`; a change landing after that is `precondition_failed` or `edit_conflict`. Answers \
the board's columns, without their cards.";

pub(super) fn notification_routes() -> Vec<Route> {
    vec![
        Route::new(
            "/notifications",
            "notification",
            vec![
                Op::get(
                    "list_notifications",
                    tracker::list_notifications,
                    Answer::json("NotificationPage"),
                )
                .doc(
                    "What you were told of",
                    "The issues that mention the token's owner, were assigned to them, got a question for them, an \
                     answer to one of theirs or a comment while they followed them, in every repo, newest first and \
                     one for each issue; at most 200 are kept. Only of issues the token may read now: the rest are \
                     left out, of `unread` too, and nothing says so. Pages are cut by position, so one that arrives \
                     between two pages can shift where the next starts.",
                )
                .needs(AnyTracker("issues:read"))
                .query(NOTIFICATIONS_QUERY),
            ],
        ),
        Route::new(
            "/notifications/read",
            "notification.read",
            vec![
                Op::post(
                    "mark_notifications_read",
                    tracker::mark_notifications_read,
                    Answer::json("NotificationsMarked"),
                )
                .doc(
                    "Mark notifications as read",
                    "Those named by what a listing said of them; one that something happened to since stays unread. \
                     One the token may not see, one that doesn't exist and one already read are passed over alike, \
                     and `marked` counts the rest. A confidential issue's takes `confidential_issues:write` too.",
                )
                .needs(AnyTracker("issues:write"))
                .body(Body::Json("NotificationsRead")),
            ],
        ),
    ]
}

pub(super) fn settings_routes() -> Vec<Route> {
    let develops = Tracker("tracker_settings:write", Developer);
    vec![
        Route::new(
            "/repos/{uid}/tracker/settings",
            "repo.tracker_settings",
            vec![
                Op::get(
                    "get_tracker_settings",
                    tracker::view_settings,
                    Answer::json("TrackerSettings").etag(),
                )
                .doc(
                    "View what issues can be",
                    "The repo's labels, and the workflow states, priorities and kinds in effect, the defaults where \
                     it has none of its own, with an `ETag` that `If-Match` on its `PATCH` takes back. A token \
                     confined to paths in the repo can't.",
                )
                .needs(Repo("tracker_settings:write", Maintainer)),
                Op::patch(
                    "update_tracker_settings",
                    tracker::update_settings,
                    Answer::json("TrackerSettings").etag(),
                )
                .doc("Change what issues can be", UPDATE_SETTINGS)
                .needs(Tracker("tracker_settings:write", Maintainer))
                .body(Body::Json("TrackerSettingsUpdate"))
                .if_match(),
            ],
        ),
        Route::new(
            "/repos/{uid}/board/columns",
            "board.columns",
            vec![
                Op::get(
                    "list_board_columns",
                    tracker::list_columns,
                    Answer::json("BoardColumns").etag(),
                )
                .doc(
                    "List the board's columns",
                    "In order, without their cards, with an `ETag` that `If-Match` on a write to them takes back. A \
                     token confined to paths in the repo can't.",
                )
                .needs(develops),
                Op::post(
                    "add_board_column",
                    tracker::add_column,
                    Answer::json("BoardColumns").created().etag(),
                )
                .doc("Add a column", COLUMN_WRITE)
                .needs(develops)
                .body(Body::Json("BoardColumnCreate"))
                .if_match(),
            ],
        ),
        Route::new(
            "/repos/{uid}/board/columns/{column}",
            "board.column",
            vec![
                Op::patch(
                    "update_board_column",
                    tracker::edit_column,
                    Answer::json("BoardColumns").etag(),
                )
                .doc("Change or move a column", COLUMN_WRITE)
                .needs(develops)
                .body(Body::Json("BoardColumnUpdate"))
                .if_match(),
                Op::delete(
                    "remove_board_column",
                    tracker::remove_column,
                    Answer::json("BoardColumns").etag(),
                )
                .doc("Remove a column without cards", COLUMN_WRITE)
                .needs(develops)
                .if_match(),
            ],
        ),
    ]
}
