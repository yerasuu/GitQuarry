use super::{count, input, object, page, reference, text, time, time_or_null, uid};
use crate::api::tokens::MAX_REPOS_PER_REQUEST;
use crate::auth::domain::pat::{DEFAULT_LIFETIME_DAYS, MAX_REPOS_PER_TOKEN, RISK_DEFAULT_LIFETIME_DAYS};
use serde_json::{Value, json};

pub(super) fn tokens() -> Vec<(&'static str, Value)> {
    vec![
        ("TokenRevoked", object(json!({ "token_uid": uid(), "label": text() }))),
        (
            "TokenRenewed",
            object(json!({
                "token_uid": uid(),
                "previous_expires_at": time_or_null(),
                "expires_at": time(),
                "max_lifetime_days": { "type": ["integer", "null"], "minimum": 1, "description": "The most days this token may be given, by what it can do; `null` when the operator sets no maximum and it administers nothing." },
            })),
        ),
        (
            "TokenRenew",
            input(
                &[],
                json!({ "days": {
                    "type": "integer",
                    "minimum": 1,
                    "description": format!("When absent, {DEFAULT_LIFETIME_DAYS}, or {RISK_DEFAULT_LIFETIME_DAYS} for a token with `repo:admin`, `repo:create`, `groups:write` or `admin:*`; the token's maximum when lower."),
                } }),
            ),
        ),
        (
            "TokenRepos",
            object(json!({
                "token_uid": uid(),
                "repos": { "type": "array", "items": object(json!({
                    "repo_uid": uid(),
                    "repo": text(),
                    "ceiling": reference("Permission"),
                    "added": { "type": "boolean", "description": "`false` for a repo the token already named, which keeps its ceiling and paths." },
                    "paths": { "type": ["array", "null"], "items": text() },
                })) },
                "named": count(),
                "max_named": { "type": "integer", "const": MAX_REPOS_PER_TOKEN },
            })),
        ),
        (
            "TokenReposAdd",
            input(
                &["repos"],
                json!({
                    "repos": { "type": "array", "items": uid(), "minItems": 1, "maxItems": MAX_REPOS_PER_REQUEST },
                    "ceiling": { "allOf": [reference("Permission")], "description": "`owner` when absent; stored at most at the owner's permission." },
                }),
            ),
        ),
        (
            "AuditPage",
            page(object(json!({
                "at": time(),
                "action": text(),
                "repo": { "type": ["string", "null"], "description": "The repo's current name; `null` for an event about no repo." },
                "request_id": { "type": ["string", "null"], "description": "The write's `Idempotency-Key`." },
                "outcome": { "type": "string", "const": "ok" },
            }))),
        ),
    ]
}
