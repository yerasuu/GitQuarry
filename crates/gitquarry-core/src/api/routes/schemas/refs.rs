use super::{enveloped, input, sha, text};
use serde_json::{Value, json};

pub(super) fn refs() -> Vec<(&'static str, Value)> {
    vec![
        (
            "Ref",
            enveloped(json!({
                "name": text(),
                "ref": { "type": "string", "description": "The full name: `refs/heads/<name>` for a branch, `refs/tags/<name>` for a tag." },
                "sha": { "allOf": [sha()], "description": "What it holds, or held until it was deleted: a commit, or the tag object of an annotated tag." },
            })),
        ),
        (
            "RefCreate",
            input(
                &["name", "target"],
                json!({
                    "name": { "type": "string", "minLength": 1, "maxLength": 255, "description": "Without `refs/heads/` or `refs/tags/`. Letters, digits, `-`, `_`, `.` and `/`." },
                    "target": { "type": "string", "minLength": 1, "maxLength": 255, "description": "The branch, tag or commit sha to create it at." },
                }),
            ),
        ),
        (
            "RefDelete",
            input(
                &[],
                json!({
                    "sha": { "allOf": [sha()], "description": "Delete it only while it holds this, else `stale_head`." },
                }),
            ),
        ),
    ]
}
