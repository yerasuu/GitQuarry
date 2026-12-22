use super::{object, reference};
use serde_json::{Value, json};

pub(super) fn tracker() -> Vec<(&'static str, Value)> {
    vec![(
        "Tracker",
        object(json!({
            "repo_uid": reference("Uid"),
            "permission": {
                "allOf": [reference("Permission")],
                "description": "The lower of the token owner's permission on the repo and the token's `tracker:*` ceiling there.",
            },
            "can": {
                "type": "array",
                "items": { "type": "string", "enum": ["read", "write"] },
                "description": "`read`: list and view issues, milestones and the board; `write`: file and change them.",
            },
        })),
    )]
}
