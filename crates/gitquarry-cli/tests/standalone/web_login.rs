//! What `gq auth login --web` refuses before anybody approves anything.

use crate::{gq, http, json};
use std::process::Output;

/// `gq auth login --web` against a server that answers a new login with
/// `status` and `body`.
fn against(status: &'static str, body: String) -> Output {
    let url = http::serve(move |head| {
        if head.starts_with("POST /_login/gq ") {
            (status, body.clone())
        } else {
            ("500 Internal Server Error", String::new())
        }
    });
    let home = tempfile::tempdir().unwrap();
    gq(
        home.path(),
        &["auth", "login", "--web", "--no-browser", "--json", "--host", &url],
    )
}

/// The code goes into a terminal and into the arguments of another program.
#[test]
fn a_server_that_answers_anything_but_a_code_is_refused() {
    let long = "A".repeat(33);
    for (code, confirmation) in [
        ("BCDF&calc", "WXYZ"),
        ("BCDF\u{1b}[2J", "WXYZ"),
        ("", "WXYZ"),
        (long.as_str(), "WXYZ"),
        ("BCDF-GHJK", "type your password"),
    ] {
        let body = serde_json::json!({ "code": code, "confirmation": confirmation, "expires_in": 600, "interval": 3 });
        let out = against("200 OK", body.to_string());
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_eq!(json(&out)["error"]["code"], "invalid_response", "{code}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("Approve this login"),
            "{out:?}"
        );
    }
}

#[test]
fn a_server_without_the_browser_login_says_what_to_use_instead() {
    let out = against("404 Not Found", "<h1>Not found</h1>".to_string());
    assert!(!out.status.success(), "{out:?}");
    let hint = json(&out)["error"]["hint"].to_string();
    assert!(hint.contains("--with-token"), "{hint}");
}

#[test]
fn what_fills_the_page_in_goes_with_web_alone() {
    let home = tempfile::tempdir().unwrap();
    let login = ["auth", "login", "--host", "https://git.example"];
    for more in [&["--with-token", "--web"][..], &["--with-token", "--use", "gq"], &[]] {
        let out = gq(home.path(), &[&login, more].concat());
        assert_eq!(out.status.code(), Some(2), "{out:?}");
    }
}
