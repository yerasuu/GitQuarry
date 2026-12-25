use gitquarry_federation::access::*;

#[test]
fn validate_peer_name_rejects_empty_control_and_separators() {
    assert!(validate_peer_name("acme-instance").is_ok());
    assert!(validate_peer_name("").is_err());
    assert!(validate_peer_name("bad\nname").is_err());
    assert!(validate_peer_name("acme/proj").is_err());
}

#[test]
fn validate_peer_name_rejects_dot_segments() {
    assert!(validate_peer_name(".").is_err());
    assert!(validate_peer_name("..").is_err());
    assert!(validate_peer_name("...").is_ok());
}

#[test]
fn a_new_peer_name_is_plain_ascii_and_safe_in_a_url() {
    for name in ["acme-instance", "git.example.org:8080", "Lab 2", "a_b", "9"] {
        assert!(validate_new_peer_name(name).is_ok(), "{name:?}");
    }
    for name in [
        "",
        "..",
        "...",
        ".hidden",
        "-rf",
        " acme",
        "acme ",
        "<b>acme</b>",
        "a\"b",
        "a&b",
        "a?b",
        "a#b",
        "%2e%2e",
        "acme/proj",
        "\u{430}cme",
        "acme\u{202e}gro",
        "ac\u{200b}me",
    ] {
        assert!(validate_new_peer_name(name).is_err(), "{name:?}");
    }
}
