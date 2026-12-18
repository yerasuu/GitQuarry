use super::{count, enveloped, flag, input, object, or_null, sha, text, text_or_null, time};
use crate::api::limits::{MAX_COMMIT_CHANGES, MAX_COMMIT_FILE_BYTES};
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
        (
            "Commit",
            enveloped(json!({
                "sha": { "anyOf": [sha(), { "type": "null" }], "description": "The new commit; `null` in a dry run." },
                "tree": sha(),
                "branch": text(),
                "parent": sha(),
                "branch_created": flag(),
                "changes": { "type": "array", "items": object(json!({
                    "op": { "type": "string", "enum": ["put", "delete", "move"] },
                    "path": text(),
                    "from": text_or_null(),
                })) },
            })),
        ),
        (
            "CommitCreate",
            input(
                &["branch", "base_sha", "message", "changes"],
                json!({
                    "branch": { "type": "string", "description": "Neither the default branch nor a protected one." },
                    "base_sha": { "allOf": [sha()], "description": "The branch's head as read; with `create_branch`, the commit the branch starts at." },
                    "message": { "type": "string", "minLength": 1, "maxLength": 65536 },
                    "create_branch": { "type": "boolean", "default": false, "description": "Make `branch`, which must not exist yet." },
                    "changes": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_COMMIT_CHANGES,
                        "description": "Each path in one change only, and never under another change's path.",
                        "items": {
                            "type": "object",
                            "required": ["path", "op"],
                            "additionalProperties": false,
                            "properties": {
                                "path": { "type": "string", "description": "From the repo root; no `.`, `..` or `.git` segment." },
                                "op": { "type": "string", "enum": ["put", "delete", "move"], "description": "`put` writes a regular file, `delete` removes a file, `move` takes the file at `from` to `path`." },
                                "content": { "type": "string", "description": "A put's text, written as UTF-8." },
                                "content_base64": { "type": "string", "contentEncoding": "base64", "description": format!("A put's bytes; at most {MAX_COMMIT_FILE_BYTES} once decoded.") },
                                "from": { "type": "string", "description": "A move's source file." },
                                "executable": { "type": "boolean", "description": "The file's mode; the one it has when absent, else not executable." },
                            },
                        },
                    },
                }),
            ),
        ),
    ]
}
