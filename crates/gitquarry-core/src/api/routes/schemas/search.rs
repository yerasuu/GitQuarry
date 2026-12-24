use super::{flag, object, reference, sha, text, text_or_null, uid, unreadable};
use serde_json::{Value, json};

pub(super) fn search() -> Vec<(&'static str, Value)> {
    let repo = reference("SearchRepo");
    vec![
        (
            "SearchRepo",
            object(json!({
                "uid": uid(),
                "url": { "type": ["string", "null"], "format": "uri", "description": "The repo's absolute API URL." },
                "full_name": text(),
            })),
        ),
        (
            "MergeRequestHit",
            json!({ "allOf": [reference("MergeRequest"), object(json!({ "repo": repo }))] }),
        ),
        (
            "CommitHit",
            object(json!({
                "repo": repo,
                "sha": sha(),
                "subject": text(),
            })),
        ),
        (
            "SearchHits",
            object(json!({
                "type": { "type": "string", "enum": ["repos", "merges", "commits"] },
                "query": text(),
                "items": {
                    "type": "array",
                    "items": { "oneOf": [reference("Repo"), reference("MergeRequestHit"), reference("CommitHit")] },
                    "description": "`Repo` for `repos`, `MergeRequestHit` for `merges`, `CommitHit` for `commits`.",
                },
                "next_cursor": text_or_null(),
                "budget_exhausted": {
                    "allOf": [flag()],
                    "description": "The page ended at the most repos one request examines, not at `limit`; `next_cursor` resumes at the next one.",
                },
                "unreadable": unreadable(),
            })),
        ),
        (
            "SearchResults",
            json!({
                "oneOf": [reference("SearchHits"), reference("Search")],
                "description": "`Search` for `type=code`, `SearchHits` otherwise.",
            }),
        ),
    ]
}
