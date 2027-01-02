use super::{
    enveloped, flag, given_role, input, object, page, partial_page, reference, text, text_or_null, texts, time, uid,
};
use crate::webhooks::WebhookEvent;
use serde_json::{Value, json};

/// A list of a [`rules`] body: it takes the place of the whole one stored.
fn names(about: &str) -> Value {
    json!({ "type": "array", "items": text(), "maxItems": 1000, "description": about })
}

pub(super) fn rules() -> Vec<(&'static str, Value)> {
    vec![
        (
            "Rules",
            enveloped(json!({
                "topics": texts(),
                "is_template": { "type": "boolean", "description": "Whether new repos can be made from it." },
                "lfs_max_blob_size": { "type": ["string", "null"], "description": "A push with a larger file outside LFS is refused; `null` for no limit." },
                "protected_branches": { "type": "array", "items": text(), "description": "Never force-pushed nor deleted, and pushed to by the repo's owners only." },
                "protected_tags": { "type": "array", "items": text(), "description": "Never moved nor deleted." },
                "require_signed_commits": { "type": "array", "items": text(), "description": "The branches that take only commits signed with a registered key." },
                "required_reviewers": { "type": "array", "items": text(), "description": "The usernames that must approve every merge request." },
            })),
        ),
        (
            "RulesUpdate",
            input(
                &[],
                json!({
                    "topics": { "type": "array", "items": { "type": "string", "pattern": "^[a-z0-9-]{1,32}$" }, "maxItems": 1000 },
                    "is_template": flag(),
                    "lfs_max_blob_size": { "type": "string", "maxLength": 32, "description": "Such as `50M`: a whole number and `B`, `K`, `M` or `G`. `\"\"` takes the limit off, which takes an owner, as raising it does." },
                    "protected_branches": names("Without `refs/heads/`. Each one added is a branch the repo has; leaving one out takes an owner."),
                    "protected_tags": names("Without `refs/tags/`. Each one added is a tag the repo has; leaving one out takes an owner."),
                    "require_signed_commits": names("Branches, without `refs/heads/`. Each one added is a branch the repo has; leaving one out takes an owner."),
                    "required_reviewers": names("Usernames. Each one added has at least reporter on the repo; leaving one out takes an owner."),
                }),
            ),
        ),
        ("DefaultBranch", enveloped(json!({ "default_branch": text() }))),
        (
            "DefaultBranchUpdate",
            input(
                &["default_branch"],
                json!({
                    "default_branch": { "type": "string", "minLength": 1, "description": "A branch the repo has, without `refs/heads/`." },
                }),
            ),
        ),
    ]
}

pub(super) fn members() -> Vec<(&'static str, Value)> {
    vec![
        (
            "RepoMember",
            object(json!({
                "user_uid": uid(),
                "username": text(),
                "role": reference("Permission"),
            })),
        ),
        ("RepoMemberPage", partial_page(reference("RepoMember"))),
        (
            "RepoMemberAdd",
            input(
                &["user", "role"],
                json!({ "user": { "allOf": [uid()], "description": "The user's uid." }, "role": given_role() }),
            ),
        ),
        ("RepoMemberUpdate", input(&["role"], json!({ "role": given_role() }))),
    ]
}

pub(super) fn webhooks() -> Vec<(&'static str, Value)> {
    vec![
        (
            "Webhook",
            object(json!({
                "id": { "type": "string", "pattern": "^[0-9a-f]{16}$" },
                "host": { "type": "string", "description": "Of the URL it goes to, whose path and query may be a credential and aren't told." },
                "events": { "type": "array", "items": { "type": "string", "enum": WebhookEvent::ALL } },
                "active": flag(),
                "created_by": { "type": "string", "description": "The username it was created under." },
                "created_at": time(),
                "updated_at": time(),
                "consecutive_failures": { "type": "integer", "minimum": 0, "description": "Deliveries failed in a row since the last that didn't." },
                "disabled_reason": { "type": ["string", "null"], "description": "Why the server stopped sending to it, if it did." },
            })),
        ),
        ("WebhookPage", page(reference("Webhook"))),
    ]
}

pub(super) fn repos() -> Vec<(&'static str, Value)> {
    vec![
        (
            "Repo",
            enveloped(json!({
                "full_name": text(),
                "namespace": text_or_null(),
                "name": text(),
                "display_name": text_or_null(),
                "description": text_or_null(),
                "visibility": reference("Visibility"),
                "archived": flag(),
                "default_branch": { "type": ["string", "null"], "description": "`null` until the first push." },
                "urls": object(json!({ "web": text_or_null(), "clone_http": text_or_null(), "clone_ssh": text_or_null() })),
            })),
        ),
        ("RepoPage", page(reference("Repo"))),
        (
            "RepoMoved",
            object(json!({ "full_name": { "type": "string", "description": "What the repo is called now." } })),
        ),
        (
            "RepoCreate",
            input(
                &["name"],
                json!({
                    "namespace": { "type": "string", "description": "A username or group; the token owner's own username when absent." },
                    "name": text(),
                    "description": text(),
                    "visibility": { "allOf": [reference("Visibility")], "description": "`private` when absent." },
                }),
            ),
        ),
        (
            "RepoFork",
            input(
                &[],
                json!({
                    "namespace": { "type": "string", "description": "The owner's username or a group they own; their username when absent." },
                    "name": { "type": "string", "description": "The source's name when absent." },
                }),
            ),
        ),
        (
            "RepoUpdate",
            input(
                &[],
                json!({
                    "description": { "type": "string", "description": "`\"\"` clears it." },
                    "visibility": {
                        "allOf": [reference("Visibility")],
                        "description": "`private`, or the one the repo already has.",
                    },
                    "archived": {
                        "type": "boolean",
                        "description": "`false` is `forbidden` on an archived repo.",
                    },
                }),
            ),
        ),
    ]
}
