use super::{count, enveloped, flag, input, object, page, reference, text, time};
use crate::domain::release::MAX_ASSET_BYTES;
use serde_json::{Value, json};

pub(super) fn releases() -> Vec<(&'static str, Value)> {
    let release = json!({
        "tag": text(),
        "title": text(),
        "notes": { "type": "string", "description": "Markdown." },
        "draft": flag(),
        "prerelease": flag(),
        "created_by": text(),
        "assets": { "type": "array", "items": reference("Asset"), "description": "In upload order." },
    });
    let mut created = release.clone();
    if let Some(fields) = created.as_object_mut() {
        fields.insert(
            "tag_created".to_string(),
            json!({ "type": "boolean", "description": "The tag did not exist and this request created it (in a dry run: would) at `target`." }),
        );
    }
    vec![
        ("Release", enveloped(release)),
        ("ReleaseCreated", enveloped(created)),
        (
            "ReleaseSummary",
            enveloped(json!({
                "tag": text(),
                "title": text(),
                "draft": flag(),
                "prerelease": flag(),
                "created_by": text(),
                "asset_count": count(),
            })),
        ),
        ("ReleasePage", page(reference("ReleaseSummary"))),
        (
            "Asset",
            object(json!({
                "name": text(),
                "size": count(),
                "content_type": text(),
                "sha256": { "type": "string", "pattern": "^[0-9a-f]{64}$" },
                "uploaded_at": time(),
                "uploaded_by": text(),
                "signed": flag(),
                "signature_verified": flag(),
                "download_url": { "type": "string", "description": "Relative to this server, like `Location`." },
            })),
        ),
        (
            "AssetUploadPreview",
            object(json!({
                "name": text(),
                "content_type": text(),
                "size": { "type": ["integer", "null"], "minimum": 0, "description": "`size`, else `Content-Length`, when sent." },
                "max_bytes": { "type": "integer", "const": MAX_ASSET_BYTES },
            })),
        ),
        (
            "ReleaseCreate",
            input(
                &["tag"],
                json!({
                    "tag": text(),
                    "target": { "type": "string", "description": "Where to create `tag` when the repo doesn't have it." },
                    "title": text(),
                    "notes": text(),
                    "generate_notes": { "type": "boolean", "default": false },
                    "draft": { "type": "boolean", "default": false },
                    "prerelease": { "type": "boolean", "default": false },
                }),
            ),
        ),
        (
            "ReleaseUpdate",
            input(
                &[],
                json!({
                    "title": text(),
                    "notes": { "type": "string", "description": "`\"\"` clears them." },
                    "draft": flag(),
                    "prerelease": flag(),
                }),
            ),
        ),
    ]
}
