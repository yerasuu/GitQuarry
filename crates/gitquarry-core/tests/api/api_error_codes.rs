//! The closed list of `/_api/v1` error codes: each string is unique and
//! documented, and each code keeps one 4xx or 5xx status.

use gitquarry_core::api::error::{ApiError, ErrorCode};
use std::collections::HashSet;

#[test]
fn every_code_is_unique_documented_and_has_one_error_status() {
    let mut seen = HashSet::new();
    for code in ErrorCode::ALL {
        let name = code.as_str();
        assert!(seen.insert(name), "duplicate code {name}");
        assert!(name.chars().all(|c| c.is_ascii_lowercase() || c == '_'), "{name}");
        assert!(!code.description().is_empty(), "{name} has no description");
        assert!(!code.default_hint().is_empty(), "{name} has no hint");
        let status = code.status();
        assert!(status.is_client_error() || status.is_server_error(), "{name}: {status}");
        assert_eq!(status, code.status(), "{name} changed status between calls");
    }
}

#[test]
fn an_error_without_its_own_hint_answers_the_codes_default() {
    for code in ErrorCode::ALL {
        let error = ApiError::new(code, "message");
        assert_eq!(error.hint(), code.default_hint());
        assert_eq!(error.with_hint("custom").hint(), "custom");
    }
}

#[test]
fn the_api_doc_table_lists_every_code_with_its_status() {
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/api.md")).unwrap();
    for code in ErrorCode::ALL {
        let row = format!("| `{}` | {} |", code.as_str(), code.status().as_u16());
        assert!(doc.contains(&row), "docs/api.md has no row `{row}`");
    }
}
