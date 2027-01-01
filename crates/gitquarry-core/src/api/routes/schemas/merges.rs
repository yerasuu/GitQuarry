use super::{
    enveloped, flag, input, object, or_null, partial_page, reference, sha, text, text_or_null, texts, time,
    time_or_null, uid, unreadable,
};
use serde_json::{Value, json};

fn merge_request_fields() -> Value {
    json!({
        "number": { "type": ["integer", "null"], "minimum": 1, "description": "`null` only in a dry run of a create." },
        "title": text(),
        "description": text(),
        "status": { "type": "string", "enum": ["open", "closed", "merged"] },
        "draft": flag(),
        "author": text(),
        "source_repo_uid": uid(),
        "source_branch": text(),
        "target_branch": text(),
        "labels": texts(),
        "assignees": texts(),
        "requested_reviewers": texts(),
        "merged_at": time_or_null(),
        "merged_by": text_or_null(),
        "merge_commit_sha": or_null(sha()),
    })
}

pub(super) fn merges() -> Vec<(&'static str, Value)> {
    let verdict = json!({ "type": "string", "enum": ["commented", "approved", "changes_requested"] });
    let mut view = merge_request_fields();
    if let Some(fields) = view.as_object_mut() {
        let details = json!({
            "source_repo": { "type": ["string", "null"], "description": "The source repo's full name; `null` when it is gone or this token can't see it." },
            "head_sha": { "anyOf": [sha(), { "type": "null" }], "description": "The source branch's head now, the one a review must name." },
            "mergeability": or_null(object(json!({ "conflicts": texts(), "fast_forwardable": flag() }))),
            "reviews": object(json!({
                "approved_by": { "type": "array", "items": text(), "description": "Who approves `head_sha` and holds a grant on the repo; without one an approval doesn't count." },
                "changes_requested_by": { "type": "array", "items": text(), "description": "Who asks for changes and has the repo through a grant, `default_permission` or being an admin; any of them blocks the merge." },
                "items": { "type": "array", "items": reference("Review"), "description": "The oldest ones, as many as fit in the answer." },
            })),
            "comments": { "type": "array", "items": reference("Comment"), "description": "The oldest ones, as many as fit in the answer." },
            "comments_total": { "type": "integer", "minimum": 0, "description": "Comments there are. More than `comments` holds: list them all at `/repos/{uid}/merges/{number}/comments`." },
            "reviews_total": { "type": "integer", "minimum": 0, "description": "Reviews there are. More than `reviews.items` holds: list them all at `/repos/{uid}/merges/{number}/reviews`." },
            "unreadable": { "type": "integer", "minimum": 0, "description": "Reviews and comments left out because the stored record is damaged; the server's log names them. Above 0, `reviews` and `comments` are incomplete." },
            "can_manage": { "type": "boolean", "description": "Whether this token may edit, close, reopen or flip the draft flag; never in an archived repo." },
            "can_merge": { "type": "boolean", "description": "Whether this token (`merge:write`) and its owner may merge here; never in an archived repo." },
        });
        if let Value::Object(details) = details {
            fields.extend(details);
        }
    }
    let anchor = |required: &[&str]| {
        json!({
            "type": "object",
            "required": required,
            "properties": {
                "path": text(),
                "side": { "type": "string", "enum": ["old", "new"] },
                "line": { "type": "integer", "minimum": 1 },
            },
        })
    };
    vec![
        ("MergeRequest", enveloped(merge_request_fields())),
        ("MergeRequestPage", partial_page(reference("MergeRequest"))),
        ("MergeRequestView", enveloped(view)),
        (
            "Review",
            object(json!({
                "author": text(),
                "verdict": verdict,
                "body": text(),
                "created_at": time(),
                "head_sha": or_null(sha()),
                "current": { "type": "boolean", "description": "Made on the current `head_sha`." },
            })),
        ),
        (
            "Comment",
            object(json!({
                "id": { "type": ["string", "null"], "description": "`null` only in the dry run of adding it." },
                "author": text(),
                "body": text(),
                "created_at": time(),
                "anchor": or_null(anchor(&["path", "side", "line"])),
            })),
        ),
        ("CommentPage", partial_page(reference("Comment"))),
        ("ReviewPage", partial_page(reference("Review"))),
        (
            "MergeResult",
            object(json!({
                "merge_commit_sha": { "anyOf": [sha(), { "type": "null" }], "description": "Where the target branch now points; `null` in a dry run." },
                "head_sha": { "anyOf": [sha(), { "type": "null" }], "description": "In a dry run, the source commit that would land." },
                "source_branch_deleted": flag(),
                "merge_request": reference("MergeRequest"),
            })),
        ),
        (
            "MergeRequestCreate",
            input(
                &["source_branch", "target_branch"],
                json!({
                    "source_repo": { "allOf": [uid()], "description": "The uid of a fork of this repo the source branch lives on; this repo when absent." },
                    "source_branch": text(),
                    "target_branch": text(),
                    "title": { "type": "string", "description": "The source tip's subject when absent or blank." },
                    "description": { "type": "string", "description": "The source tip's body when absent or blank." },
                }),
            ),
        ),
        (
            "MergeRequestUpdate",
            input(
                &[],
                json!({
                    "title": text(),
                    "description": { "type": "string", "description": "`\"\"` clears it." },
                    "labels": { "type": "array", "items": text(), "description": "The whole list; `[]` clears it." },
                    "assignees": { "type": "array", "items": text(), "description": "Usernames; the whole list." },
                    "reviewers": { "type": "array", "items": text(), "description": "Usernames asked to review; the whole list." },
                }),
            ),
        ),
        (
            "MergeRequestIssues",
            object(json!({
                "items": {
                    "type": "array",
                    "items": object(json!({
                        "number": { "type": "integer", "minimum": 1 },
                        "title": text(),
                        "status": { "type": "string", "enum": ["open", "closed"] },
                        "kind": text_or_null(),
                        "linked": { "type": "boolean", "description": "Linked by hand." },
                        "by_keyword": { "type": "boolean", "description": "The title or description says `closes #N`." },
                        "closes": { "type": "boolean", "description": "What its link says or, without one, `by_keyword`." },
                        "blocked": { "type": ["boolean", "null"], "description": "An open issue blocks it; `null` when not known." },
                        "open_children": { "type": ["integer", "null"], "minimum": 0, "description": "`null` when not known." },
                        "confidential": { "type": "boolean", "description": "Whether only some of those who read the repo's issues may see this one." },
                    })),
                },
                "target_branch_closes": { "type": "boolean", "description": "Whether a merge into the target branch closes issues, as the repo is set." },
                "will_close": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "description": "Those of `items` that merging now closes; empty once it isn't open." },
                "partial": { "type": "boolean", "description": "The text closes more issues than are listed." },
                "unreadable": unreadable(),
            })),
        ),
        (
            "MergeRequestIssuesUpdate",
            input(
                &[],
                json!({
                    "add": {
                        "type": "array",
                        "maxItems": 50,
                        "items": input(
                            &["number"],
                            json!({
                                "number": { "type": "integer", "minimum": 1 },
                                "closes": { "type": ["boolean", "null"], "description": "Whether merging closes it. When absent, a link there is stays as it is and a new one closes the issue unless its kind groups work, as an epic or a feature does, and the text doesn't close it either." },
                            }),
                        ),
                    },
                    "remove": { "type": "array", "maxItems": 50, "items": { "type": "integer", "minimum": 1 } },
                }),
            ),
        ),
        (
            "CommentCreate",
            input(
                &["body"],
                json!({
                    "body": text(),
                    "anchor": {
                        "allOf": [anchor(&["path", "line"])],
                        "description": "A diff line to hang the comment off (`side` is `new` when absent); the thread when absent.",
                    },
                }),
            ),
        ),
        (
            "ReviewCreate",
            input(
                &["verdict"],
                json!({
                    "verdict": verdict,
                    "body": text(),
                    "head_sha": { "anyOf": [sha(), { "type": "null" }], "description": "The `head_sha` the view answered; `null` only when the source branch is gone." },
                }),
            ),
        ),
        (
            "MergeOptions",
            input(
                &[],
                json!({
                    "strategy": { "type": "string", "enum": ["merge", "squash", "rebase", "fast_forward"], "default": "merge" },
                    "delete_source_branch": { "type": "boolean", "default": false, "description": "Deletes a same-repo source branch once merged, unless protected, the default branch or moved since the merged commit." },
                }),
            ),
        ),
    ]
}
