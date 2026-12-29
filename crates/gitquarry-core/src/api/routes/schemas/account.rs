use super::{
    enveloped, flag, input, object, or_null, page, partial_page, reference, text, text_or_null, time_or_null, uid,
};
use serde_json::{Value, json};

fn quota() -> Value {
    json!({ "type": ["integer", "null"], "minimum": 0, "description": "Bytes; `null` is unlimited." })
}

/// A preference as answered: one of `values`, or `null` for no personal
/// pick.
fn pick(values: &[&str]) -> Value {
    json!({ "anyOf": [{ "type": "string", "enum": values }, { "type": "null" }], "description": "`null`: no personal pick." })
}

/// A preference as sent: one of `values`, `""` clearing it where allowed.
fn preference(values: &[&str]) -> Value {
    json!({ "type": "string", "enum": values })
}

/// The roles in a group a token gives.
fn role() -> Value {
    json!({ "type": "string", "enum": ["guest", "reporter", "developer"] })
}

pub(super) fn account() -> Vec<(&'static str, Value)> {
    vec![
        (
            "User",
            enveloped(json!({
                "username": text(),
                "account": or_null(object(json!({
                    "email": text_or_null(),
                    "is_admin": flag(),
                    "is_federation_moderator": flag(),
                    "has_password": flag(),
                    "totp_enabled": flag(),
                    "storage_quota_bytes": quota(),
                    "preferences": object(json!({
                        "text_size": pick(&["sm", "md", "lg"]),
                        "theme": pick(&["dark", "light"]),
                        "density": pick(&["dense", "airy"]),
                        "locale": pick(&["es", "en"]),
                        "favorites_public": flag(),
                    })),
                }))),
            })),
        ),
        ("UserPage", partial_page(reference("User"))),
        (
            "UserCreate",
            input(
                &["username"],
                json!({
                    "username": text(),
                }),
            ),
        ),
        (
            "UserUpdate",
            input(
                &[],
                json!({
                    "text_size": preference(&["sm", "md", "lg"]),
                    "theme": preference(&["", "dark", "light"]),
                    "density": preference(&["", "dense", "airy"]),
                    "locale": preference(&["", "es", "en"]),
                    "favorites_public": flag(),
                    "storage_quota_bytes": quota(),
                }),
            ),
        ),
        (
            "Group",
            enveloped(json!({
                "name": { "type": "string", "description": "The full path, which is also its repo namespace." },
                "parent_uid": or_null(uid()),
                "description": text_or_null(),
                "storage_quota_bytes": quota(),
                "role": {
                    "anyOf": [reference("Permission"), { "type": "null" }],
                    "description": "The token owner's own tier: the highest on the group or an ancestor.",
                },
                "members": {
                    "type": "array",
                    "description": "The group's own members; inherited ones are left out.",
                    "items": object(json!({
                        "user_uid": uid(),
                        "username": { "type": ["string", "null"], "description": "`null` once the user is gone." },
                        "role": reference("Permission"),
                    })),
                },
            })),
        ),
        ("GroupPage", partial_page(reference("Group"))),
        (
            "GroupCreate",
            input(
                &["name"],
                json!({
                    "name": { "type": "string", "description": "One path segment." },
                    "description": text(),
                    "parent": { "allOf": [uid()], "description": "The parent group's uid; a top-level group when absent." },
                }),
            ),
        ),
        (
            "GroupUpdate",
            input(
                &[],
                json!({
                    "description": { "type": "string", "description": "`\"\"` clears it." },
                    "storage_quota_bytes": quota(),
                }),
            ),
        ),
        (
            "GroupMemberAdd",
            input(
                &["user", "role"],
                json!({ "user": { "allOf": [uid()], "description": "The user's uid." }, "role": role() }),
            ),
        ),
        ("GroupMemberUpdate", input(&["role"], json!({ "role": role() }))),
        (
            "Token",
            enveloped(json!({
                "owner_uid": uid(),
                "label": text(),
                "kind": { "type": "string", "enum": ["git", "api"] },
                "scopes": or_null(json!({ "type": "array", "items": reference("Scope") })),
                "create_in": reference("CreateIn"),
                "adds_created": flag(),
                "repos": {
                    "type": "array",
                    "items": object(json!({
                        "repo_uid": uid(),
                        "ceiling": reference("Permission"),
                        "paths": { "type": ["array", "null"], "items": text(), "description": "`null` when the whole repo is open to the token." },
                    })),
                },
                "namespaces": {
                    "type": "array",
                    "items": object(json!({ "uid": uid(), "ceiling": reference("Permission") })),
                    "description": "Each group, or the owner for their personal namespace, whose repos the token reaches, those to come and those of its subgroups included.",
                },
                "expires_at": time_or_null(),
                "last_used_at": time_or_null(),
                "current": { "type": "boolean", "description": "The token this request authenticated with." },
            })),
        ),
        ("TokenPage", page(reference("Token"))),
        (
            "TokenUpdate",
            input(
                &[],
                json!({
                    "label": text(),
                    "scopes": {
                        "type": "array",
                        "items": reference("Scope"),
                        "description": "Every scope it is to have. Refused for a git token. One held to some places by `create_in` stays held to them while `repo:create` is among the scopes.",
                    },
                    "repos": {
                        "type": "array",
                        "items": input(
                            &["repo_uid", "ceiling"],
                            json!({
                                "repo_uid": uid(),
                                "ceiling": reference("Permission"),
                                "paths": {
                                    "type": ["array", "null"],
                                    "items": text(),
                                    "description": "The path list it is to have; the present one when absent, the whole repo when `null`.",
                                },
                            }),
                        ),
                        "description": "Every repo it is to have.",
                    },
                    "expires_days": { "type": "integer", "minimum": 1, "description": "Days from now it expires; later than it would, no later than this token does." },
                }),
            ),
        ),
    ]
}
