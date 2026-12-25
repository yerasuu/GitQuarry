//! What a sister's ban list may do here: bans arrive bounded and with
//! bounded text, a local unban outlives the next reconciliation, a sister
//! can't ban another sister, and a ban lands by name even when the URL it
//! carries no longer passes today's rules.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::access;
use gitquarry_federation::domain::peer;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::instance_client;
use gitquarry_federation::sister::{self, BanAction, BanEventWire, SisterBanEntry};
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_test_support::{backend, cipher, federation_state, send};
use s3db::{Backend, Cipher};
use std::sync::Arc;

async fn link(backend: &dyn Backend, cipher: &Cipher, name: &str, git_base_url: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: format!("https://{name}.example"),
        git_base_url: git_base_url.to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(backend, cipher, &peer, None).await.unwrap();
}

fn ban(peer_name: &str, git_base_url: &str) -> BanEventWire {
    BanEventWire {
        peer_name: peer_name.to_string(),
        git_base_url: git_base_url.to_string(),
        web_base_url: None,
        action: BanAction::Ban,
        reason: Some("abuse".to_string()),
        banned_by: "bob".to_string(),
        banned_at: None,
    }
}

async fn is_banned(backend: &dyn Backend, cipher: &Cipher, name: &str) -> bool {
    access::get_peer(backend, cipher, name)
        .await
        .unwrap()
        .is_some_and(|p| p.banned)
}

/// A sister at `http://127.0.0.1:<port>` whose `/_federation/sister/bans`
/// always answers `bans`, stored here as a confirmed sister named `sis`.
async fn spawn_sister(backend: &dyn Backend, cipher: &Cipher, bans: Vec<SisterBanEntry>) -> Peer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let body = serde_json::to_vec(&bans).unwrap();
    let app = axum::Router::new().route(
        "/_federation/sister/bans",
        axum::routing::get(move || {
            let body = body.clone();
            async move { ([("content-type", "application/json")], body) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let peer = Peer {
        name: "sis".to_string(),
        web_base_url: url.clone(),
        git_base_url: url,
        ..Default::default()
    };
    let _ = access::put_peer(backend, cipher, &peer, None).await.unwrap();
    sister::request(backend, cipher, "sis").await.unwrap();
    sister::confirm_after_handshake(backend, cipher, "sis", "shared")
        .await
        .unwrap();
    access::get_peer(backend, cipher, "sis").await.unwrap().unwrap()
}

fn entry(peer_name: &str, git_base_url: &str) -> SisterBanEntry {
    SisterBanEntry {
        peer_name: peer_name.to_string(),
        git_base_url: git_base_url.to_string(),
        web_base_url: None,
        ban_reason: "abuse".to_string(),
        banned_by: "bob".to_string(),
        banned_at: None,
    }
}

async fn banned_by_sis(backend: &dyn Backend, cipher: &Cipher) -> usize {
    access::list_all_peers(backend, cipher)
        .await
        .unwrap()
        .iter()
        .filter(|p| p.banned && p.synced_from_sister.as_deref() == Some("sis"))
        .count()
}

#[tokio::test]
async fn a_sister_brings_a_bounded_number_of_bans_per_round_and_in_total() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let flood = (0..600)
        .map(|i| entry(&format!("stub{i}"), &format!("https://stub{i}.example")))
        .collect();
    let sis = spawn_sister(backend, &cipher, flood).await;

    sister::reconcile_with_sister(backend, &cipher, &sis, "shared", AllowInsecure)
        .await
        .unwrap();
    assert!(banned_by_sis(backend, &cipher).await <= 50);

    for _ in 0..12 {
        sister::reconcile_with_sister(backend, &cipher, &sis, "shared", AllowInsecure)
            .await
            .unwrap();
    }
    assert_eq!(banned_by_sis(backend, &cipher).await, 500);
}

#[tokio::test]
async fn a_ban_list_too_long_is_refused_rather_than_cut() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let list = |count| vec![entry("stub", "https://stub.example"); count];
    let sis = spawn_sister(backend, &cipher, list(20_000)).await;
    let listed = instance_client::fetch_sister_bans(&sis.web_base_url, "shared", AllowInsecure)
        .await
        .unwrap();
    assert_eq!(listed.len(), 20_000);

    let dir = tempfile::tempdir().unwrap();
    let backend = gitquarry_test_support::backend(dir.path());
    let backend = backend.as_ref();
    let sis = spawn_sister(backend, &cipher, list(20_001)).await;
    let refused = sister::reconcile_with_sister(backend, &cipher, &sis, "shared", AllowInsecure)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().ends_with("listed more than 20000 bans"),
        "{refused:#}"
    );
    assert_eq!(banned_by_sis(backend, &cipher).await, 0);
}

#[tokio::test]
async fn a_sister_ban_carries_bounded_text() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let event = BanEventWire {
        reason: Some(format!("line\none\u{7}{}", "r".repeat(10_000))),
        banned_by: format!("admin\n{}", "b".repeat(1000)),
        banned_at: Some(format!("<script>{}", "t".repeat(1000))),
        ..ban("stranger", "https://stranger.example")
    };

    sister::apply_ban_event(backend, &cipher, "sis", &event).await.unwrap();

    let stored = access::get_peer(backend, &cipher, "stranger").await.unwrap().unwrap();
    assert!(stored.banned);
    let reason = stored.ban_reason.unwrap();
    assert!(reason.chars().count() <= 500, "{} chars", reason.chars().count());
    assert!(!reason.contains(char::is_control));
    assert!(reason.starts_with("line one"));
    assert!(stored.banned_by.chars().count() <= 64);
    assert!(!stored.banned_by.contains(char::is_control));
    let at = stored.banned_at.unwrap();
    assert_eq!(at.len(), "2026-01-01T00:00:00Z".len(), "{at}");
    assert!(!at.contains('<'));
}

#[tokio::test]
async fn a_local_ban_reason_is_held_to_what_a_sister_accepts() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    link(backend, &cipher, "acme", "https://acme.example").await;

    let long = "r".repeat(501);
    assert!(
        peer::ban(backend, &cipher, "acme", &long, "admin", AllowInsecure)
            .await
            .is_err()
    );
    assert!(
        peer::ban(backend, &cipher, "acme", "a\u{7}b", "admin", AllowInsecure)
            .await
            .is_err()
    );
    assert!(!is_banned(backend, &cipher, "acme").await);
    assert!(
        peer::ban(backend, &cipher, "acme", &"r".repeat(500), "admin", AllowInsecure)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_local_unban_outlives_the_sister_that_still_lists_the_ban() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    link(backend, &cipher, "acme", "https://acme.example").await;
    let sis = spawn_sister(backend, &cipher, vec![entry("acme", "https://acme.example")]).await;
    sister::reconcile_with_sister(backend, &cipher, &sis, "shared", AllowInsecure)
        .await
        .unwrap();
    assert!(is_banned(backend, &cipher, "acme").await);

    assert!(peer::unban(backend, &cipher, "acme", AllowInsecure).await.unwrap());
    sister::reconcile_with_sister(backend, &cipher, &sis, "shared", AllowInsecure)
        .await
        .unwrap();
    sister::apply_ban_event(backend, &cipher, "sis", &ban("acme", "https://acme.example"))
        .await
        .unwrap();
    assert!(!is_banned(backend, &cipher, "acme").await);

    // Banning it here again is the admin's own decision, and so is lifting it.
    assert!(
        peer::ban(backend, &cipher, "acme", "local", "admin", AllowInsecure)
            .await
            .unwrap()
    );
    assert!(is_banned(backend, &cipher, "acme").await);
}

#[tokio::test]
async fn relinking_a_peer_drops_the_local_override() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    link(backend, &cipher, "acme", "https://acme.example").await;
    sister::apply_ban_event(backend, &cipher, "sis", &ban("acme", "https://acme.example"))
        .await
        .unwrap();
    peer::unban(backend, &cipher, "acme", AllowInsecure).await.unwrap();

    peer::delete(backend, &cipher, "acme").await.unwrap();
    link(backend, &cipher, "acme", "https://acme.example").await;
    sister::apply_ban_event(backend, &cipher, "sis", &ban("acme", "https://acme.example"))
        .await
        .unwrap();
    assert!(is_banned(backend, &cipher, "acme").await);
}

#[tokio::test]
async fn a_sister_cannot_ban_a_sister_or_itself() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    for name in ["sis", "other-sis", "pending"] {
        link(backend, &cipher, name, &format!("https://{name}.example")).await;
        sister::request(backend, &cipher, name).await.unwrap();
    }
    for name in ["sis", "other-sis"] {
        sister::confirm_after_handshake(backend, &cipher, name, &format!("secret-{name}"))
            .await
            .unwrap();
    }

    for name in ["sis", "other-sis", "pending"] {
        let _ = sister::apply_ban_event(backend, &cipher, "sis", &ban(name, &format!("https://{name}.example"))).await;
        assert!(!is_banned(backend, &cipher, name).await, "{name}");
    }
}

#[tokio::test]
async fn a_sister_ban_lands_on_a_linked_peer_whose_stored_url_fails_todays_rules() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    // Linked before userinfo in a peer URL was refused.
    link(backend, &cipher, "legacy", "https://user@legacy.example").await;

    sister::apply_ban_event(backend, &cipher, "sis", &ban("legacy", "https://user@legacy.example"))
        .await
        .unwrap();

    assert!(is_banned(backend, &cipher, "legacy").await);
    let stored = access::get_peer(backend, &cipher, "legacy").await.unwrap().unwrap();
    assert_eq!(stored.git_base_url, "https://user@legacy.example");
}

#[tokio::test]
async fn a_sister_ban_for_an_unknown_name_with_a_bad_url_lands_as_a_stub_without_it() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();

    for (name, url) in [
        ("a", "https://user@a.example"),
        ("b", "--upload-pack=sh"),
        ("c", "file:///etc"),
    ] {
        sister::apply_ban_event(backend, &cipher, "sis", &ban(name, url))
            .await
            .unwrap();
        let stored = access::get_peer(backend, &cipher, name).await.unwrap().unwrap();
        assert!(stored.banned, "{name}");
        assert_eq!(stored.git_base_url, "", "{name}");
    }
}

#[tokio::test]
async fn reconcile_applies_a_ban_whose_url_fails_todays_rules() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    link(backend, &cipher, "legacy", "https://user@legacy.example").await;
    let sis = spawn_sister(backend, &cipher, vec![entry("legacy", "https://user@legacy.example")]).await;

    sister::reconcile_with_sister(backend, &cipher, &sis, "shared", AllowInsecure)
        .await
        .unwrap();

    assert!(is_banned(backend, &cipher, "legacy").await);
}

#[tokio::test]
async fn a_sister_ban_makes_no_stub_under_a_misleading_name_but_still_reaches_a_linked_one() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    link(backend, &cipher, "Jos\u{e9} #1", "https://jose.example").await;

    for name in ["\u{430}cme", "<b>acme", "acme\u{202e}gro", "-rf"] {
        assert!(
            sister::apply_ban_event(backend, &cipher, "sis", &ban(name, "https://x.example"))
                .await
                .is_err(),
            "{name:?}"
        );
        assert!(
            access::get_peer(backend, &cipher, name).await.unwrap().is_none(),
            "{name:?}"
        );
    }

    sister::apply_ban_event(backend, &cipher, "sis", &ban("Jos\u{e9} #1", "https://jose.example"))
        .await
        .unwrap();
    assert!(is_banned(backend, &cipher, "Jos\u{e9} #1").await);
}

/// Over HTTP so the refusals and the origin are what a real admin gets.
#[tokio::test]
async fn a_local_ban_of_a_peer_a_sister_banned_becomes_this_instances_own() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    link(backend, cipher, "acme", "https://acme.example").await;
    sister::apply_ban_event(backend, cipher, "sis", &ban("acme", "https://acme.example"))
        .await
        .unwrap();

    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("csrf=csrf-from-core&action=ban_peer&name=acme&reason=ours"))
        .unwrap();
    assert_eq!(send(&router(Arc::clone(&state)), req).await.status, StatusCode::OK);

    let stored = access::get_peer(backend, cipher, "acme").await.unwrap().unwrap();
    assert_eq!(stored.synced_from_sister, None);
    assert_eq!(stored.banned_by, "alice");
    let lifted = BanEventWire {
        action: BanAction::Unban,
        ..ban("acme", "https://acme.example")
    };
    sister::apply_ban_event(backend, cipher, "sis", &lifted).await.unwrap();
    assert!(is_banned(backend, cipher, "acme").await);
}

#[tokio::test]
async fn lifting_a_ban_taken_over_from_a_sister_sticks() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    // `acme` is taken over while the sister's ban stands, `other` banned
    // here after its sister ban had been lifted; `stranger` was never linked.
    link(backend, &cipher, "acme", "https://acme.example").await;
    link(backend, &cipher, "other", "https://other.example").await;
    let listed = ["acme", "other", "stranger"].map(|name| entry(name, &format!("https://{name}.example")));
    let sis = spawn_sister(backend, &cipher, listed.to_vec()).await;
    let reconcile = || sister::reconcile_with_sister(backend, &cipher, &sis, "shared", AllowInsecure);
    reconcile().await.unwrap();
    assert!(peer::unban(backend, &cipher, "other", AllowInsecure).await.unwrap());

    for name in ["acme", "other", "stranger"] {
        assert!(
            peer::ban(backend, &cipher, name, "ours", "admin", AllowInsecure)
                .await
                .unwrap()
        );
        assert!(peer::unban(backend, &cipher, name, AllowInsecure).await.unwrap());
    }
    reconcile().await.unwrap();

    for name in ["acme", "other", "stranger"] {
        assert!(!is_banned(backend, &cipher, name).await, "{name}");
    }
}

#[tokio::test]
async fn one_unban_is_enough_when_a_sister_had_banned_the_peer_too() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    for name in ["pushed", "listed"] {
        link(backend, &cipher, name, &format!("https://{name}.example")).await;
        assert!(
            peer::ban(backend, &cipher, name, "ours", "admin", AllowInsecure)
                .await
                .unwrap()
        );
    }
    let bans = ["pushed", "listed"].map(|name| entry(name, &format!("https://{name}.example")));
    let sis = spawn_sister(backend, &cipher, bans.to_vec()).await;
    let reconcile = || sister::reconcile_with_sister(backend, &cipher, &sis, "shared", AllowInsecure);

    sister::apply_ban_event(backend, &cipher, "sis", &ban("pushed", "https://pushed.example"))
        .await
        .unwrap();
    reconcile().await.unwrap();
    for name in ["pushed", "listed"] {
        let stored = access::get_peer(backend, &cipher, name).await.unwrap().unwrap();
        assert!(stored.banned && stored.synced_from_sister.is_none(), "{stored:?}");
        assert_eq!(stored.ban_reason.as_deref(), Some("ours"));
        assert!(peer::unban(backend, &cipher, name, AllowInsecure).await.unwrap());
    }
    reconcile().await.unwrap();

    for name in ["pushed", "listed"] {
        assert!(!is_banned(backend, &cipher, name).await, "{name}");
    }
}

/// Versions that list every ban, not only their own, send this instance's
/// back: no decision of the sister's to override.
#[tokio::test]
async fn a_local_ban_echoed_back_leaves_later_sister_bans_in_force() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    link(backend, &cipher, "acme", "https://acme.example").await;
    assert!(
        peer::ban(backend, &cipher, "acme", "ours", "admin", AllowInsecure)
            .await
            .unwrap()
    );
    let own = access::get_peer(backend, &cipher, "acme").await.unwrap().unwrap();
    let echo = BanEventWire {
        reason: own.ban_reason,
        banned_by: own.banned_by,
        banned_at: own.banned_at,
        ..ban("acme", "https://acme.example")
    };
    sister::apply_ban_event(backend, &cipher, "sis", &echo).await.unwrap();
    assert!(peer::unban(backend, &cipher, "acme", AllowInsecure).await.unwrap());

    sister::apply_ban_event(backend, &cipher, "sis", &ban("acme", "https://acme.example"))
        .await
        .unwrap();

    assert!(is_banned(backend, &cipher, "acme").await);
}
