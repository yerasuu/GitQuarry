use super::{flag, object, text};
use serde_json::{Value, json};

pub(super) fn packages() -> Vec<(&'static str, Value)> {
    vec![(
        "PackageRemoval",
        object(json!({
            "format": text(),
            "name": text(),
            "versions": { "type": "array", "items": text(), "description": "The versions deleted, or that a dry run would delete." },
            "package_removed": flag(),
            "freed_bytes": { "type": ["integer", "null"], "minimum": 0, "description": "What the namespace's quota usage went down by; `null` for a dry run." },
        })),
    )]
}
