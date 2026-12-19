use axum::http::{HeaderMap, HeaderValue};
use gitquarry_wire::ipc::{AcceptedTokens, INTERNAL_TOKEN_HEADER, wire_version_matches};

fn with_token(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(INTERNAL_TOKEN_HEADER, HeaderValue::from_str(token).unwrap());
    headers
}

#[test]
fn token_matches_only_the_exact_secret() {
    let accepted = AcceptedTokens::new("s3cret-token".to_owned(), None);
    assert!(accepted.matches(&with_token("s3cret-token")));
    assert!(!accepted.matches(&with_token("s3cret-tokeN")));
    assert!(!accepted.matches(&with_token("s3cret")));
    assert!(!accepted.matches(&with_token("s3cret-token-and-more")));
    assert!(!accepted.matches(&HeaderMap::new()));
}

#[test]
fn during_a_rotation_both_tokens_match_and_nothing_else() {
    let accepted = AcceptedTokens::new("new-token".to_owned(), Some("old-token".to_owned()));
    assert!(accepted.matches(&with_token("new-token")));
    assert!(accepted.matches(&with_token("old-token")));
    assert!(!accepted.matches(&with_token("third-token")));
    assert!(!accepted.matches(&with_token("")));
    assert!(!accepted.matches(&HeaderMap::new()));
}

#[test]
fn wire_version_matches_requires_the_exact_current_version() {
    let mut headers = HeaderMap::new();
    // Missing header at all: an old caller that predates this check.
    assert!(!wire_version_matches(&headers));
    headers.insert(
        gitquarry_wire::WIRE_VERSION_HEADER,
        (gitquarry_wire::WIRE_PROTOCOL_VERSION + 1).to_string().parse().unwrap(),
    );
    assert!(!wire_version_matches(&headers));
    headers.insert(
        gitquarry_wire::WIRE_VERSION_HEADER,
        gitquarry_wire::WIRE_PROTOCOL_VERSION.to_string().parse().unwrap(),
    );
    assert!(wire_version_matches(&headers));
}
