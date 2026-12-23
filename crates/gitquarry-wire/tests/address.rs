//! How a URL someone else supplied is named in logs and pages.

use gitquarry_wire::address::shown_url;

#[test]
fn a_shown_url_keeps_the_address_and_drops_the_credentials() {
    for (url, shown) in [
        ("https://peer.example", "https://peer.example"),
        (
            "https://user:hunter2@peer.example:8443/git",
            "https://peer.example:8443/git",
        ),
        ("https://hunter2@peer.example/", "https://peer.example/"),
        ("https://peer.example/@scope/x", "https://peer.example/@scope/x"),
        ("ssh://git@peer.example:2222", "ssh://git@peer.example:2222"),
        ("ssh://git:hunter2@peer.example", "ssh://git@peer.example"),
        ("", ""),
    ] {
        assert_eq!(shown_url(url), shown, "{url}");
    }
    for url in [
        "user:hunter2@peer.example",
        "https://user:hunter2@peer.example:99999",
        "https://u:hunter2@",
    ] {
        assert!(!shown_url(url).contains("hunter2"), "{url}");
    }
}
