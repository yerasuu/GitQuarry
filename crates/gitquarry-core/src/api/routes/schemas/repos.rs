use super::{enveloped, flag, input, object, page, reference, text, text_or_null};
use serde_json::{Value, json};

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
