use super::{
    enveloped, input, object, or_null, partial_page, reference, text, text_or_null, texts, time, time_or_null,
    unreadable,
};
use crate::domain::inbox::MAX_NOTICES;
use crate::domain::issue_fields::MAX_ISSUE_CHOICES;
use crate::domain::tracker_catalogues::{MAX_LABEL_NAME_LEN, MAX_LABELS};
use crate::domain::workflow::MAX_WORKFLOW_STATES;
use gitquarry_wire::tracker::{
    MAX_ISSUE_TIME_ESTIMATE, MAX_QUESTION_BYTES, MAX_TIME_ENTRY_MINUTES, MAX_TIME_NOTE_BYTES,
};
use serde_json::{Value, json};

pub(super) fn tracker() -> Vec<(&'static str, Value)> {
    let number = json!({ "type": "integer", "minimum": 1 });
    let numbers = json!({ "type": "array", "items": number });
    let number_or_null = or_null(number);
    let question_text = json!({ "type": "string", "minLength": 1, "maxLength": MAX_QUESTION_BYTES });
    let issue = enveloped(json!({
        "number": { "type": ["integer", "null"], "minimum": 1, "description": "`null` only in a dry run of a create." },
        "title": text(),
        "body": text(),
        "status": { "type": "string", "enum": ["open", "closed"] },
        "state": { "type": "string", "description": "The workflow state's id; may name one the repo has since deleted, which reads as open." },
        "author": text(),
        "assignees": texts(),
        "labels": texts(),
        "milestone": number_or_null,
        "parent": number_or_null,
        "blocks": numbers,
        "blocked_by": numbers,
        "estimate": { "type": ["integer", "null"], "minimum": 0, "description": "Story points." },
        "time_estimate": { "type": ["integer", "null"], "minimum": 1, "description": "Minutes the work is expected to take." },
        "time_spent": { "type": ["integer", "null"], "minimum": 0, "description": "Minutes logged by everybody. This and `time_partial` are `null` but in the view asked for `time`." },
        "time_partial": { "type": ["boolean", "null"], "description": "Damaged entries are missing from `time_spent`." },
        "priority": text_or_null(),
        "kind": text_or_null(),
        "closed_by": { "type": ["string", "null"], "description": "Who closed it, or `!N` for a merge request; `null` while open and, when a merge request closed it, for a token that can't read the repo's merge requests." },
        "closed_at": time_or_null(),
        "close_reason": or_null(json!({
            "type": "object",
            "required": ["type"],
            "properties": {
                "type": { "type": "string", "enum": ["manual", "merge_request", "unknown"] },
                "number": { "type": "integer", "minimum": 1, "description": "The merge request, for `merge_request`; absent for a token that can't read the repo's merge requests." },
            },
            "description": "`null` while open and on an issue closed before reasons were recorded; `unknown` is a reason a newer tracker records.",
        })),
        "locked": { "type": "boolean", "description": "Only developers of the repo may comment while set. Read-only: set from the web UI." },
        "pinned": { "type": "boolean", "description": "Listed first on the repo's issue list while open; at most 3 per repo. Read-only: set from the web UI." },
        "confidential": { "type": "boolean", "description": "Only developers of the repo, its author and its assignees see it. Whoever doesn't gets `not_found`." },
    }));
    let choice = |what: &str| {
        json!({
            "type": ["string", "null"],
            "minLength": 1,
            "maxLength": 64,
            "description": format!("One of the repo's {what} ids; `null` clears it."),
        })
    };
    let day = |what: &str| json!({ "type": ["string", "null"], "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$", "description": what });
    let time_fields = || {
        json!({
            "minutes": { "type": "integer", "minimum": 1, "maximum": MAX_TIME_ENTRY_MINUTES },
            "day": { "type": "string", "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$", "description": "When it was spent, `YYYY-MM-DD`, not in the future: tomorrow in UTC at the latest." },
            "note": { "type": "string", "maxLength": MAX_TIME_NOTE_BYTES, "description": "Only whoever reads the entry reads it." },
        })
    };
    let subscription = |what: &str| {
        json!({
            "type": "string",
            "enum": ["default", "subscribed", "muted"],
            "description": format!("{what} `subscribed`: every new comment. `muted`: no comment, and taking part in it doesn't subscribe; a mention or an assignment is still told. `default`: its author and its assignees are told of comments, and commenting or being mentioned subscribes."),
        })
    };
    let create = input(
        &["title"],
        json!({
            "title": { "type": "string", "minLength": 1, "maxLength": 256 },
            "body": { "type": "string", "maxLength": 65536 },
            "priority": choice("priority"),
            "kind": {
                "type": ["string", "null"],
                "minLength": 1,
                "maxLength": 64,
                "description": "One of the repo's kind ids; `null` for none. One whose level isn't deeper than the parent's is refused.",
            },
            "parent": {
                "type": ["integer", "null"],
                "minimum": 1,
                "description": "The issue of this repo to file it under; `null` for none. One that doesn't exist, or whose kind's level isn't above the new issue's, is refused and nothing is filed.",
            },
            "labels": { "type": "array", "items": text(), "description": "Of the repo's labels; one it doesn't have files nothing." },
            "assignees": { "type": "array", "items": text(), "description": "Usernames of accounts with access to the repo; any other files nothing." },
            "milestone": { "type": ["integer", "null"], "minimum": 1, "description": "An open milestone of the repo; `null` for none." },
            "estimate": { "type": ["integer", "null"], "minimum": 0, "maximum": 1000, "description": "Story points; `null` for none." },
            "confidential": { "type": "boolean", "default": false, "description": "`true` files it for the developers of the repo, its author and its assignees alone; the token needs `confidential_issues:write`." },
        }),
    );
    let update = input(
        &[],
        json!({
            "title": { "type": "string", "minLength": 1, "maxLength": 256 },
            "body": { "type": "string", "maxLength": 65536, "description": "`\"\"` clears it." },
            "labels": { "type": "array", "items": text(), "description": "Of the repo's labels; the whole list, `[]` clears it." },
            "assignees": { "type": "array", "items": text(), "description": "Usernames; the whole list, `[]` clears it." },
            "milestone": { "type": ["integer", "null"], "minimum": 1, "description": "`null` takes the issue off its milestone." },
            "priority": choice("priority"),
            "kind": {
                "type": ["string", "null"],
                "minLength": 1,
                "maxLength": 64,
                "description": "One of the repo's kind ids; `null` clears it. One whose level isn't deeper than the parent's, or isn't above every child's, is refused.",
            },
            "parent": {
                "type": ["integer", "null"],
                "minimum": 1,
                "description": "The issue of this repo to put it under; `null` takes it out. One that already sits under it, or whose kind's level isn't above its own, is refused.",
            },
            "time_estimate": { "type": ["integer", "null"], "minimum": 1, "maximum": MAX_ISSUE_TIME_ESTIMATE, "description": "Minutes the work is expected to take; `null` clears it." },
            "confidential": { "type": "boolean", "description": "`true` hides it from all but the developers of the repo, its author and its assignees; `false` shows it, its comments and its timeline to whoever reads the repo's issues, and takes the `ETag` of the issue in `If-Match` (`if_match` in a batch). The token needs `confidential_issues:write`." },
        }),
    );
    let comment = input(
        &["body"],
        json!({ "body": { "type": "string", "minLength": 1, "maxLength": 65536 } }),
    );
    // An operation is its endpoint's body plus `op` and what its path held.
    let operation = |op: &str, body: &Value, extra: Value| {
        let mut schema = body.clone();
        let needs_number = extra.get("number").is_some();
        if let Some(properties) = schema["properties"].as_object_mut() {
            properties.insert("op".to_string(), json!({ "const": op }));
            if let Value::Object(extra) = extra {
                properties.extend(extra);
            }
        }
        if let Some(required) = schema["required"].as_array_mut() {
            required.push(json!("op"));
            if needs_number {
                required.push(json!("number"));
            }
        }
        schema
    };
    let at = json!({ "number": { "type": "integer", "minimum": 1 } });
    let none = || input(&[], json!({}));
    vec![
        (
            "Tracker",
            object(json!({
                "repo_uid": reference("Uid"),
                "permission": {
                    "allOf": [reference("Permission")],
                    "description": "The lower of the token owner's permission on the repo and the token's `issues` ceiling there.",
                },
                "can": {
                    "type": "array",
                    "items": { "type": "string", "enum": ["read", "write"] },
                    "description": "`read`: list and view issues, milestones and the board; `write`: file and change them.",
                },
            })),
        ),
        ("Issue", issue),
        ("IssuePage", partial_page(reference("Issue"))),
        (
            "IssueKinds",
            object(json!({
                "kinds": {
                    "type": "array",
                    "items": object(json!({
                        "id": { "type": "string", "description": "What an issue's `kind` takes and answers." },
                        "name": text(),
                        "level": { "type": ["integer", "null"], "minimum": 1, "description": "Its place in the hierarchy, 1 the highest; `null` nests anywhere." },
                    })),
                },
            })),
        ),
        ("IssueCreate", create.clone()),
        ("IssueUpdate", update.clone()),
        (
            "IssueComment",
            object(json!({
                "id": { "type": ["string", "null"], "description": "`null` only in the dry run of adding it." },
                "author": text(),
                "body": text(),
                "created_at": time(),
                "etag": { "type": ["string", "null"], "description": "What `If-Match` takes to edit it; `null` in that dry run and where the tracker gives no version." },
            })),
        ),
        ("IssueCommentPage", partial_page(reference("IssueComment"))),
        (
            "IssueTimelineEntry",
            json!({
                "type": "object",
                "required": ["kind", "id", "created_at", "actor"],
                "properties": {
                    "kind": { "type": "string", "enum": ["comment", "event"] },
                    "id": { "type": "string", "description": "The thread id; entries are ordered by it." },
                    "created_at": time(),
                    "actor": { "type": ["string", "null"], "description": "The comment's author or the event's actor; `null` on an event recorded before actors were kept." },
                    "body": { "type": "string", "description": "Of a `comment`." },
                    "etag": { "type": ["string", "null"], "description": "Of a `comment`: what `If-Match` takes to edit it." },
                    "type": {
                        "type": "string",
                        "enum": [
                            "renamed", "labeled", "unlabeled", "assigned", "unassigned", "milestone_changed",
                            "priority_changed", "kind_changed", "estimate_changed", "time_estimate_changed", "closed",
                            "closed_by_merge_request", "referenced_by_merge_request", "reopened", "state_changed",
                            "parent_changed", "blocks_added", "blocks_removed", "blocked_by_added",
                            "blocked_by_removed", "related_added", "related_removed", "merge_request_linked",
                            "merge_request_unlinked", "locked", "unlocked",
                            "pinned", "unpinned", "made_confidential", "made_public", "unknown"
                        ],
                        "description": "Of an `event`; `unknown` is one a newer tracker records, and `referenced_by_merge_request`, `merge_request_linked` and `merge_request_unlinked` are left out for a token that can't read the repo's merge requests, which gets `closed_by_merge_request` without its `number`. `time_estimate_changed`, in minutes, is only for developers of the repo and for whoever made the change. The fields of the type follow: `from`/`to`, `label`, `user`, `state`, `number`, `closes`, `issue`.",
                    },
                },
                "additionalProperties": true,
            }),
        ),
        (
            "IssueTimelinePage",
            object(json!({
                "items": { "type": "array", "items": reference("IssueTimelineEntry") },
                "next_cursor": { "type": ["string", "null"], "description": "Pass back as `cursor` for the next page; `null` on the last." },
                "partial": { "type": "boolean", "description": "Older events exist beyond the cap the tracker reads and were left out." },
                "unreadable": unreadable(),
            })),
        ),
        ("IssueCommentCreate", comment.clone()),
        (
            "RelatedIssues",
            object(json!({
                "items": {
                    "type": "array",
                    "items": object(json!({
                        "number": { "type": "integer", "minimum": 1 },
                        "title": text(),
                        "status": { "type": "string", "enum": ["open", "closed"] },
                        "kind": text_or_null(),
                        "confidential": { "type": "boolean", "description": "Whether only some of those who read the repo's issues may see this one." },
                    })),
                },
                "unreadable": unreadable(),
            })),
        ),
        (
            "IssueQuestion",
            object(json!({
                "id": { "type": ["string", "null"], "description": "Unique within the issue; `null` only in the dry run of asking." },
                "issue": { "type": "integer", "minimum": 1 },
                "asked_by": text(),
                "to": { "type": "string", "description": "The username of the person asked, as it was then. The account decides who answers: whoever takes the name later can't." },
                "body": text(),
                "created_at": time(),
                "state": { "type": "string", "enum": ["open", "answered", "withdrawn", "unknown"], "description": "`unknown` is one a newer tracker records." },
                "answer": or_null(object(json!({ "body": text(), "created_at": time() }))),
                "withdrawn": or_null(object(json!({ "by": text(), "at": time() }))),
                "recipient_has_access": { "type": ["boolean", "null"], "description": "Whether the person asked can still see the issue. Only in a list, on an open question, to a token that may write there as a developer; `null` otherwise." },
            })),
        ),
        ("IssueQuestionPage", partial_page(reference("IssueQuestion"))),
        (
            "IssueQuestionCreate",
            input(
                &["to", "body"],
                json!({
                    "to": { "type": "string", "description": "The username of the one person asked." },
                    "body": question_text,
                }),
            ),
        ),
        (
            "IssueQuestionAnswer",
            input(&["body"], json!({ "body": question_text })),
        ),
        (
            "IssueQuestionReassign",
            input(
                &["to"],
                json!({ "to": { "type": "string", "description": "The username of the person asked from now on." } }),
            ),
        ),
        (
            "IssueTimeEntry",
            object(json!({
                "id": { "type": ["string", "null"], "description": "Unique within the issue; `null` only in the dry run of logging it." },
                "issue": { "type": "integer", "minimum": 1 },
                "user": { "type": "string", "description": "The username of who spent it and logged it, as it was then. The account decides whose it is: whoever takes the name later can't change it. Empty, as the rest, only in the answer to deleting a damaged one." },
                "minutes": { "type": "integer", "minimum": 0, "description": "0 only in the answer to deleting a damaged one." },
                "day": { "type": "string", "description": "`YYYY-MM-DD`, by the calendar of whoever logged it." },
                "note": text(),
                "created_at": time(),
                "edited_at": time_or_null(),
            })),
        ),
        (
            "IssueTimePage",
            object(json!({
                "time_spent": { "type": "integer", "minimum": 0, "description": "Minutes logged by everybody, whatever entries the token reads." },
                "time_estimate": { "type": ["integer", "null"], "minimum": 1, "description": "The issue's, in minutes." },
                "items": { "type": "array", "items": reference("IssueTimeEntry"), "description": "Those the token may read." },
                "next_cursor": { "type": ["string", "null"], "description": "Pass back as `cursor` for the next page; `null` on the last." },
                "unreadable": { "type": "integer", "minimum": 0, "description": "Damaged entries of the issue, missing from `time_spent` too." },
            })),
        ),
        ("IssueTimeCreate", input(&["minutes", "day"], time_fields())),
        ("IssueTimeUpdate", input(&[], time_fields())),
        (
            "IssueSubscription",
            object(json!({ "state": subscription("What the token's owner is told of it.") })),
        ),
        (
            "IssueSubscriptionUpdate",
            input(
                &["state"],
                json!({ "state": subscription("What to be told of it from now on.") }),
            ),
        ),
        (
            "Notification",
            object(json!({
                "repo_uid": text(),
                "repo": { "type": "string", "description": "`namespace/name`, as it is called now." },
                "issue": { "type": "integer", "minimum": 1 },
                "title": { "type": "string", "description": "The issue's, as it is now." },
                "confidential": { "type": "boolean", "description": "Not everybody who reads the repo sees the issue." },
                "reason": { "type": "string", "enum": ["asked", "assigned", "answered", "mentioned", "commented"], "description": "The strongest since it was last read, in the order of the enum: `asked` is a question put to them, `answered` an answer to one of theirs." },
                "at": { "type": "string", "format": "date-time", "description": "When it last happened. Marking it as read takes it unchanged." },
                "read": { "type": "boolean" },
            })),
        ),
        (
            "NotificationPage",
            object(json!({
                "items": { "type": "array", "items": reference("Notification") },
                "next_cursor": { "type": ["string", "null"], "description": "Pass back as `cursor` for the next page; `null` on the last." },
                "unread": { "type": "integer", "minimum": 0, "description": "Of all that the token may read, whatever the page and the filter." },
            })),
        ),
        (
            "NotificationsRead",
            input(
                &["notifications"],
                json!({
                    "notifications": {
                        "type": "array",
                        "maxItems": MAX_NOTICES,
                        "items": input(
                            &["repo_uid", "issue", "at"],
                            json!({
                                "repo_uid": text(),
                                "issue": { "type": "integer", "minimum": 1 },
                                "at": { "type": "string", "description": "As the listing gave it." },
                            }),
                        ),
                    },
                }),
            ),
        ),
        (
            "NotificationsMarked",
            object(
                json!({ "marked": { "type": "integer", "minimum": 0, "description": "How many weren't read before; in a dry run, how many it would mark." } }),
            ),
        ),
        (
            "IssueMergeRequests",
            object(json!({
                "items": {
                    "type": "array",
                    "items": object(json!({
                        "number": { "type": "integer", "minimum": 1 },
                        "title": text(),
                        "status": { "type": "string", "enum": ["open", "closed", "merged"] },
                        "closes": { "type": "boolean", "description": "Merging it into a branch that closes issues closes this one." },
                    })),
                },
                "unreadable": unreadable(),
            })),
        ),
        (
            "RelatedIssuesUpdate",
            input(
                &[],
                json!({
                    "add": { "type": "array", "maxItems": 50, "items": at["number"] },
                    "remove": { "type": "array", "maxItems": 50, "items": at["number"] },
                }),
            ),
        ),
        (
            "IssueBatchRequest",
            input(
                &["operations"],
                json!({
                    "operations": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": crate::api::tracker::MAX_OPERATIONS,
                        "items": { "oneOf": [
                            operation("create", &create, json!({})),
                            operation("edit", &update, json!({
                                "number": at["number"],
                                "if_match": {
                                    "type": ["string", "null"],
                                    "description": "The `ETag` a read of the issue answered, quotes included; the edit is `edit_conflict` once the issue moved past it.",
                                },
                            })),
                            operation("close", &none(), at.clone()),
                            operation("reopen", &none(), at.clone()),
                            operation("comment", &comment, at),
                        ] },
                    },
                }),
            ),
        ),
        (
            "IssueBatch",
            object(json!({
                "results": {
                    "type": "array",
                    "description": "One result per operation, in the order of `operations`.",
                    "items": {
                        "type": "object",
                        "required": ["index", "status", "headers", "body"],
                        "properties": {
                            "index": { "type": "integer", "minimum": 0, "description": "The operation's position in `operations`." },
                            "status": { "type": "integer", "description": "The HTTP status its own request would have answered." },
                            "headers": {
                                "type": "object",
                                "additionalProperties": text(),
                                "description": "Its `etag` and `location`, the ones it sent, by lowercase name.",
                            },
                            "body": { "description": "Its JSON answer: an `Issue` or `IssueComment` on a 2xx, an `Error` otherwise; `null` when left out." },
                            "body_omitted": { "type": "boolean", "description": "`true` when the body was left out to keep the answer within `[api] max_response_bytes`; absent otherwise." },
                        },
                    },
                },
            })),
        ),
        (
            "Milestone",
            enveloped(json!({
                "number": { "type": ["integer", "null"], "minimum": 1, "description": "`null` only in a dry run of a create." },
                "title": text(),
                "description": text(),
                "due_date": { "type": ["string", "null"], "description": "`YYYY-MM-DD`; `null` when it has none. A milestone older than the tracker's date check may hold other text." },
                "start_date": { "type": ["string", "null"], "description": "`YYYY-MM-DD`; `null` when it has none." },
                "overdue": { "type": "boolean", "description": "Open and past its due date, by the tracker's clock." },
                "status": { "type": "string", "enum": ["open", "closed"] },
                "open_issues": { "type": "integer", "minimum": 0 },
                "closed_issues": { "type": "integer", "minimum": 0 },
                "time_spent": { "type": ["integer", "null"], "minimum": 0, "description": "Minutes logged on its issues, those the token may see. This and the next three are `null` but in the view asked for `time`." },
                "time_estimate": { "type": ["integer", "null"], "minimum": 0, "description": "The sum of their time estimates, in minutes." },
                "issues_without_time_estimate": { "type": ["integer", "null"], "minimum": 0, "description": "How many have none: what was spent on them is in `time_spent` with nothing in `time_estimate` to compare it with." },
                "time_partial": { "type": ["boolean", "null"], "description": "Something damaged is missing from the sums, or may be." },
            })),
        ),
        ("MilestonePage", partial_page(reference("Milestone"))),
        (
            "MilestoneCreate",
            input(
                &["title"],
                json!({
                    "title": { "type": "string", "minLength": 1, "maxLength": 256 },
                    "description": { "type": "string", "maxLength": 16384 },
                    "due_date": day("`null` or absent for none."),
                    "start_date": day("`null` or absent for none."),
                }),
            ),
        ),
        (
            "MilestoneUpdate",
            input(
                &[],
                json!({
                    "title": { "type": "string", "minLength": 1, "maxLength": 256 },
                    "description": { "type": "string", "maxLength": 16384, "description": "`\"\"` clears it." },
                    "due_date": day("`null` clears it."),
                    "start_date": day("`null` clears it."),
                }),
            ),
        ),
        (
            "Board",
            enveloped(json!({
                "columns": {
                    "type": "array",
                    "items": object(json!({
                        "index": { "type": "integer", "minimum": 0, "description": "Its position, which `column` in a card's path takes." },
                        "name": text(),
                        "bound_state": { "type": ["string", "null"], "description": "The workflow state an issue takes on entering the column; may name one the repo has since deleted, which leaves the column unbound." },
                        "wip_limit": { "type": ["integer", "null"], "minimum": 0 },
                        "cards": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["id", "type"],
                                "properties": {
                                    "id": { "type": ["integer", "null"], "minimum": 0, "description": "`null` only on a card a dry run adds." },
                                    "type": { "type": "string", "enum": ["issue", "merge_request", "note"] },
                                    "number": { "type": "integer", "minimum": 1, "description": "The issue or merge request, for those types; absent on a merge request for a token that can't read the repo's merge requests." },
                                    "text": { "type": "string", "description": "The note's text, for `note`." },
                                },
                            },
                        },
                    })),
                },
            })),
        ),
        (
            "BoardCardCreate",
            json!({
                "type": "object",
                "required": ["type"],
                "properties": {
                    "type": { "type": "string", "enum": ["issue", "merge_request", "note"], "description": "`merge_request` takes a token that can read the repo's merge requests." },
                    "number": { "type": "integer", "minimum": 1, "description": "Required for `issue` and `merge_request`." },
                    "text": { "type": "string", "minLength": 1, "maxLength": 2048, "description": "Required for `note`." },
                },
                "additionalProperties": false,
            }),
        ),
        (
            "BoardCardMove",
            input(
                &["column"],
                json!({
                    "column": { "type": "integer", "minimum": 0, "description": "The destination column's `index`." },
                    "position": { "type": ["integer", "null"], "minimum": 0, "description": "Index in the destination once the card has left its place; past the end or absent appends." },
                }),
            ),
        ),
    ]
}

/// A list of a [`settings`] body: it takes the place of the whole one stored.
fn entries(max: usize, required: &[&str], fields: Value) -> Value {
    json!({ "type": "array", "maxItems": max, "items": input(required, fields) })
}

pub(super) fn settings() -> Vec<(&'static str, Value)> {
    let id = json!({ "type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,31}$", "description": "What an issue holds." });
    let choice_name = json!({ "type": "string", "minLength": 1, "maxLength": 32 });
    let level = json!({ "type": ["integer", "null"], "minimum": 1, "maximum": 16, "description": "Its place in the hierarchy, 1 the highest; `null` nests anywhere." });
    let terminal = json!({ "type": "boolean", "description": "Whether an issue in it is closed." });
    let column = |name: Value, extra: Option<(&str, Value)>| {
        let mut fields = json!({
            "name": name,
            "bound_state": { "type": ["string", "null"], "description": "One of the repo's states, which an issue takes on entering the column; `null` for none." },
            "wip_limit": { "type": ["integer", "null"], "minimum": 1, "maximum": 999, "description": "How many cards it should hold at most; it refuses none. `null` for no limit." },
        });
        if let Some((field, schema)) = extra {
            fields[field] = schema;
        }
        fields
    };
    let column_name = json!({ "type": "string", "minLength": 1, "maxLength": 64 });
    vec![
        (
            "TrackerSettings",
            enveloped(json!({
                "labels": { "type": "array", "items": object(json!({ "name": text(), "color": text() })), "description": "By name." },
                "states": {
                    "type": "array",
                    "items": object(json!({ "id": id, "name": text(), "terminal": terminal })),
                    "description": "The workflow, in order.",
                },
                "priorities": {
                    "type": "array",
                    "items": object(json!({ "id": id, "name": text() })),
                    "description": "In order, the highest first.",
                },
                "kinds": { "type": "array", "items": object(json!({ "id": id, "name": text(), "level": level })) },
            })),
        ),
        (
            "TrackerSettingsUpdate",
            input(
                &[],
                json!({
                    "labels": entries(MAX_LABELS, &["name", "color"], json!({
                        "name": { "type": "string", "minLength": 1, "maxLength": MAX_LABEL_NAME_LEN, "description": "With no comma." },
                        "color": { "type": "string", "pattern": "^#[0-9a-fA-F]{6}$" },
                    })),
                    "states": entries(MAX_WORKFLOW_STATES, &["id", "name", "terminal"], json!({
                        "id": id,
                        "name": { "type": "string", "minLength": 1, "maxLength": 64, "description": "With no `|`, as in priorities and kinds." },
                        "terminal": terminal,
                    })),
                    "priorities": entries(MAX_ISSUE_CHOICES, &["id", "name"], json!({ "id": id, "name": choice_name })),
                    "kinds": entries(MAX_ISSUE_CHOICES, &["id", "name"], json!({ "id": id, "name": choice_name, "level": level })),
                }),
            ),
        ),
        (
            "BoardColumns",
            enveloped(json!({
                "columns": {
                    "type": "array",
                    "items": object(json!({
                        "index": { "type": "integer", "minimum": 0, "description": "Its position, which `column` in a path takes." },
                        "name": text(),
                        "bound_state": { "type": ["string", "null"], "description": "The workflow state an issue takes on entering the column; may name one the repo has since deleted, which leaves the column unbound." },
                        "wip_limit": { "type": ["integer", "null"], "minimum": 0 },
                    })),
                },
            })),
        ),
        ("BoardColumnCreate", input(&["name"], column(column_name.clone(), None))),
        (
            "BoardColumnUpdate",
            input(
                &[],
                column(
                    column_name,
                    Some((
                        "position",
                        json!({ "type": ["integer", "null"], "minimum": 0, "description": "Where it goes, with its cards, once out of its place; past the end is the last one. Absent leaves it there." }),
                    )),
                ),
            ),
        ),
    ]
}
