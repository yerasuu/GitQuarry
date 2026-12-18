use super::{count, flag, object, or_null, sha, text, text_or_null, time};
use serde_json::{Value, json};

pub(super) fn code() -> Vec<(&'static str, Value)> {
    vec![
        (
            "Tree",
            object(json!({
                "revision": sha(),
                "path": text(),
                "items": { "type": "array", "items": object(json!({
                    "name": text(),
                    "path": { "type": "string", "description": "From the repo root, ready to pass back as `path`." },
                    "type": { "type": "string", "enum": ["blob", "tree", "commit"] },
                    "mode": text(),
                    "size": { "type": ["integer", "null"], "minimum": 0, "description": "`null` for a tree or a submodule." },
                    "sha": sha(),
                })) },
                "next_cursor": text_or_null(),
            })),
        ),
        (
            "Blob",
            object(json!({
                "revision": sha(),
                "path": text(),
                "sha": sha(),
                "mode": text(),
                "size": count(),
                "binary": { "type": "boolean", "description": "Not UTF-8 text; `content` is then `null`." },
                "truncated": { "type": "boolean", "description": "`content` stops early because of the byte cap; ask again from `end_line + 1`." },
                "lines": { "type": ["integer", "null"], "minimum": 0, "description": "Lines in the whole file; `null` when too large to count." },
                "start_line": { "type": ["integer", "null"], "minimum": 1 },
                "end_line": { "type": ["integer", "null"], "minimum": 1 },
                "content": text_or_null(),
            })),
        ),
        (
            "Commits",
            object(json!({
                "revision": sha(),
                "path": text(),
                "since": or_null(sha()),
                "items": { "type": "array", "items": object(json!({
                    "sha": sha(),
                    "author": object(json!({ "name": text(), "email": text() })),
                    "date": time(),
                    "subject": text(),
                })) },
                "next_cursor": text_or_null(),
            })),
        ),
        (
            "Diff",
            object(json!({
                "revision": sha(),
                "base": sha(),
                "path": text(),
                "files": { "type": "array", "items": object(json!({
                    "path": text(),
                    "additions": { "type": ["integer", "null"], "minimum": 0, "description": "`null` for a binary file." },
                    "deletions": { "type": ["integer", "null"], "minimum": 0 },
                    "binary": flag(),
                })) },
                "patch": { "type": "string", "description": "Unified diff of `files`, ending on a whole line." },
                "truncated": flag(),
            })),
        ),
        (
            "Search",
            object(json!({
                "revision": sha(),
                "query": text(),
                "path": text(),
                "items": { "type": "array", "items": object(json!({
                    "path": text(),
                    "line": { "type": "integer", "minimum": 1 },
                    "text": text(),
                })) },
                "next_cursor": text_or_null(),
                "truncated": { "type": "boolean", "description": "More lines match than the search scans; a narrower `path` or query reaches them." },
            })),
        ),
    ]
}
