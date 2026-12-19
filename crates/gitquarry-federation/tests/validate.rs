use gitquarry_federation::validate::PeerTransport::{AllowInsecure, SecureOnly};
use gitquarry_federation::validate::*;

#[test]
fn accepts_the_supported_schemes() {
    assert!(validate_web_base_url("https://acme.example", SecureOnly).is_ok());
    assert!(validate_git_base_url("https://acme.example", SecureOnly).is_ok());
    assert!(validate_git_base_url("ssh://acme.example:2222", SecureOnly).is_ok());
}

#[test]
fn rejects_http_by_default_even_on_loopback() {
    for url in [
        "http://acme.example",
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
        "http://localhost:8080",
    ] {
        let err = validate_web_base_url(url, SecureOnly).unwrap_err();
        assert!(
            err.to_string().contains("insecure peers are not allowed"),
            "{url}: {err}"
        );
        assert!(validate_git_base_url(url, SecureOnly).is_err(), "{url}");
    }
    let err = validate_web_base_url("http://acme.example", SecureOnly).unwrap_err();
    assert!(err.to_string().contains("allow_insecure_peers"));
}

#[test]
fn accepts_http_only_with_the_opt_in() {
    assert!(validate_web_base_url("http://acme.example", AllowInsecure).is_ok());
    assert!(validate_web_base_url("http://127.0.0.1:8080", AllowInsecure).is_ok());
    assert!(validate_git_base_url("http://acme.example", AllowInsecure).is_ok());
}

#[test]
fn the_opt_in_never_widens_the_scheme_list() {
    assert!(validate_web_base_url("ftp://acme.example", AllowInsecure).is_err());
    assert!(validate_web_base_url("ssh://acme.example:2222", AllowInsecure).is_err());
    assert!(validate_git_base_url("git://acme.example:9418", AllowInsecure).is_err());
}

#[test]
fn a_stored_url_is_judged_by_its_scheme_alone() {
    assert!(require_secure_transport("https://acme.example", SecureOnly).is_ok());
    assert!(require_secure_transport("HTTPS://acme.example", SecureOnly).is_ok());
    assert!(require_secure_transport("ssh://acme.example", SecureOnly).is_ok());
    assert!(require_secure_transport("http://acme.example", SecureOnly).is_err());
    assert!(require_secure_transport("HTTP://acme.example", SecureOnly).is_err());
    // A sister's ban stub has no web URL at all; it must not count as secure.
    assert!(require_secure_transport("", SecureOnly).is_err());
    assert!(require_secure_transport("http://acme.example", AllowInsecure).is_ok());
}

#[test]
fn rejects_empty_bad_scheme_and_whitespace() {
    assert!(validate_web_base_url("", SecureOnly).is_err());
    assert!(validate_web_base_url("ftp://acme.example", SecureOnly).is_err());
    assert!(validate_web_base_url("https:// acme.example", SecureOnly).is_err());
    assert!(validate_web_base_url("https://", SecureOnly).is_err());
}

#[test]
fn rejects_the_dropped_git_daemon_scheme() {
    assert!(validate_git_base_url("git://acme.example:9418", SecureOnly).is_err());
    assert!(validate_web_base_url("git://acme.example:9418", SecureOnly).is_err());
}

#[test]
fn rejects_a_non_http_web_base_url() {
    assert!(validate_web_base_url("ssh://acme.example:2222", SecureOnly).is_err());
}
