//! What a module reports for core's audit trail, from one end to the other.

use axum::http::{HeaderMap, HeaderValue};
use axum::response::IntoResponse;
use gitquarry_wire::{AUDIT_HEADER, AuditNote, take_audit, with_audit};

fn note(target: &str, detail: Option<&str>) -> AuditNote {
    AuditNote {
        action: "peer.ban".to_string(),
        target: target.to_string(),
        detail: detail.map(str::to_string),
    }
}

fn relayed(note: &AuditNote) -> Option<AuditNote> {
    take_audit(with_audit("page".into_response(), note).headers_mut())
}

#[test]
fn a_note_arrives_as_it_was_sent() {
    for sent in [
        note("acme", None),
        note(
            "Jos\u{e9} #1?",
            Some("web=https://a.example:8080 git=ssh://a.example & more"),
        ),
    ] {
        assert_eq!(relayed(&sent).as_ref(), Some(&sent));
    }
}

#[test]
fn line_breaks_and_excess_text_are_cut_without_losing_the_entry() {
    let got = relayed(&note("acme", Some("one\r\ntwo"))).unwrap();
    assert_eq!(got.detail.as_deref(), Some("one  two"));
    let got = relayed(&note("acme", Some(&"\u{e9}".repeat(100_000)))).unwrap();
    assert_eq!(got.detail.unwrap(), "\u{e9}".repeat(1024));
}

#[test]
fn an_unreadable_or_repeated_header_is_taken_off_and_ignored() {
    for values in [
        &["garbage"][..],
        &["action=peer.ban"],
        &["target=acme"],
        &["action=&target=acme"],
        &["action=Peer%0Aban&target=acme"],
        &["action=peer.ban&target=acme", "action=peer.ban&target=other"],
    ] {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(AUDIT_HEADER, HeaderValue::from_static(value));
        }
        assert_eq!(take_audit(&mut headers), None, "{values:?}");
        assert!(headers.is_empty(), "{values:?}");
    }
    assert_eq!(take_audit(&mut HeaderMap::new()), None);
}
