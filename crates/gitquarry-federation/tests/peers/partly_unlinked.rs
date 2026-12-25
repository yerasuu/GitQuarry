//! What an unlink, or the end of a sister relationship, that fails partway
//! leaves for core's audit trail (#1080).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::access;
use gitquarry_federation::domain::{peer, peer_credential};
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::sister;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::{AuditNote, Uid};
use s3db::Backend;
use std::path::Path;
use std::sync::Arc;

async fn store(state: &FederationState, name: &str, url: &str, banned_by_sister: bool) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        access_level: PeerAccessLevel::Full,
        link_id: name.to_string(),
        banned: banned_by_sister,
        synced_from_sister: banned_by_sister.then(|| "sis".to_string()),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

/// A sister `sis` that banned `bad` and `evil`, the first linked here a second
/// time as `twin`, and that alice has a credential for.
async fn with_sister(dir: &Path) -> Arc<FederationState> {
    let state = federation_state(dir, "http://127.0.0.1:1");
    store(&state, "sis", "http://127.0.0.1:1", false).await;
    store(&state, "bad", "http://127.0.0.7:1", true).await;
    store(&state, "twin", "http://127.0.0.7:1", false).await;
    store(&state, "evil", "http://127.0.0.8:1", true).await;
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    sister::request(backend, cipher, "sis").await.unwrap();
    sister::confirm_after_handshake(backend, cipher, "sis", "shared")
        .await
        .unwrap();
    peer_credential::set(backend, cipher, &Uid::new(), "sis", "of-alice", "")
        .await
        .unwrap();
    state
}

/// `POST /_peers` unlinking `name`, over `bucket`.
async fn unlink(dir: &Path, bucket: Arc<dyn Backend>, name: &str) -> (String, Option<AuditNote>) {
    peers_action(dir, bucket, "delete_peer", name).await
}

/// `POST /_peers` doing `action` on `name`, over `bucket`.
async fn peers_action(dir: &Path, bucket: Arc<dyn Backend>, action: &str, name: &str) -> (String, Option<AuditNote>) {
    let mut state = Arc::into_inner(federation_state(dir, "http://127.0.0.1:1")).unwrap();
    state.backend = bucket;
    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("action={action}&name={name}")))
        .unwrap();
    let mut page = send(&router(Arc::new(state)), req).await;
    let note = gitquarry_wire::take_audit(&mut page.headers);
    (page.body, note)
}

fn removal(detail: Option<&str>) -> Option<AuditNote> {
    Some(AuditNote {
        action: "peer.remove".to_string(),
        target: "sis".to_string(),
        detail: detail.map(str::to_string),
    })
}

#[tokio::test]
async fn a_sister_the_bucket_keeps_is_reported_with_all_that_went_before() {
    let dir = tempfile::tempdir().unwrap();
    let state = with_sister(dir.path()).await;
    let keeps = Undeletable::over(Arc::clone(&state.backend), ".conf/peers/sis.json");

    let (page, note) = unlink(dir.path(), keeps, "sis").await;

    assert!(page.contains("still linked"), "{page}");
    let done = "incomplete: not unlinked: couldn't delete 'sis', it is still linked; sister relationship ended; \
                credentials deleted: 2; links reset to browse_only: 1 ('twin'); bans lifted: 2 ('bad', 'evil')";
    assert_eq!(note, removal(Some(done)));

    let (_, note) = unlink(dir.path(), Arc::clone(&state.backend), "sis").await;
    assert_eq!(note, removal(None));
}

#[tokio::test]
async fn an_unlink_that_lifts_only_some_bans_names_those() {
    let dir = tempfile::tempdir().unwrap();
    let state = with_sister(dir.path()).await;
    let (admins, cipher) = (Arc::clone(&state.backend), Arc::clone(&state.cipher));
    let busy = Interrupted::new(
        Arc::clone(&state.backend),
        Before::Put,
        ".conf/peers/evil.json",
        async move {
            peer::set_rate_limit_override(admins.as_ref(), &cipher, "evil", Some(7))
                .await
                .unwrap();
        },
    );

    let (_, note) = unlink(dir.path(), Arc::new(busy), "sis").await;

    let detail = note.expect("nothing for the audit trail").detail.unwrap();
    assert!(detail.starts_with("incomplete: not unlinked: "), "{detail}");
    assert!(detail.ends_with("bans lifted: 1 ('bad')"), "{detail}");
    let evil = access::get_peer(state.backend.as_ref(), &state.cipher, "evil").await;
    assert!(evil.unwrap().unwrap().banned);
}

/// As when another admin unlinked it before this one's bans were lifted.
#[tokio::test]
async fn the_bans_of_a_sister_that_is_already_gone_are_reported_too() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    store(&state, "bad", "http://127.0.0.7:1", true).await;

    let (page, note) = unlink(dir.path(), Arc::clone(&state.backend), "sis").await;

    assert!(page.contains("sis"), "{page}");
    let detail = note.expect("nothing for the audit trail").detail.unwrap();
    assert!(detail.starts_with("incomplete: not unlinked: "), "{detail}");
    assert!(detail.ends_with("; bans lifted: 1 ('bad')"), "{detail}");
}

#[tokio::test]
async fn an_unlink_that_changes_nothing_is_not_reported() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    store(&state, "acme", "http://127.0.0.7:1", false).await;
    let keeps = Undeletable::over(Arc::clone(&state.backend), ".conf/peers/acme.json");

    let (page, note) = unlink(dir.path(), keeps, "acme").await;

    assert!(page.contains("still linked"), "{page}");
    assert_eq!(note, None);
    let (_, note) = unlink(dir.path(), Arc::clone(&state.backend), "nobody").await;
    assert_eq!(note, None);
}

fn ended(detail: Option<&str>) -> Option<AuditNote> {
    Some(AuditNote {
        action: "peer.end_sister".to_string(),
        target: "sis".to_string(),
        detail: detail.map(str::to_string),
    })
}

/// The relationship was over and some bans lifted, with no entry at all.
#[tokio::test]
async fn an_ending_that_lifts_only_some_bans_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let state = with_sister(dir.path()).await;
    let (admins, cipher) = (Arc::clone(&state.backend), Arc::clone(&state.cipher));
    let busy = Interrupted::new(
        Arc::clone(&state.backend),
        Before::Put,
        ".conf/peers/evil.json",
        async move {
            peer::set_rate_limit_override(admins.as_ref(), &cipher, "evil", Some(7))
                .await
                .unwrap();
        },
    );

    let (_, note) = peers_action(dir.path(), Arc::new(busy), "end_sister", "sis").await;

    let detail = note.expect("nothing for the audit trail").detail.unwrap();
    assert!(detail.starts_with("incomplete: "), "{detail}");
    assert!(
        detail.ends_with("; sister relationship ended; links reset to browse_only: 1 ('twin'); bans lifted: 1 ('bad')"),
        "{detail}"
    );

    // The retry has only the bans left to lift, and is a success.
    let (_, note) = peers_action(dir.path(), Arc::clone(&state.backend), "end_sister", "sis").await;
    assert_eq!(note, ended(None));
}

#[tokio::test]
async fn an_ending_that_changes_nothing_is_not_reported() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");

    let (page, note) = peers_action(dir.path(), Arc::clone(&state.backend), "end_sister", "nobody").await;

    assert!(page.contains("nobody"), "{page}");
    assert_eq!(note, None);
}

/// `POST /_federation/sister/end` as `sis` calls it, over `bucket`.
async fn sister_ends(dir: &Path, bucket: Arc<dyn Backend>) -> (StatusCode, Option<AuditNote>) {
    let mut state = Arc::into_inner(federation_state(dir, "http://127.0.0.1:1")).unwrap();
    state.backend = bucket;
    let req = Request::post("/_federation/sister/end")
        .header("authorization", "Bearer shared")
        .body(Body::empty())
        .unwrap();
    let mut page = send(&router(Arc::new(state)), req).await;
    let note = gitquarry_wire::take_audit(&mut page.headers);
    (page.status, note)
}

#[tokio::test]
async fn an_ending_by_the_sister_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let state = with_sister(dir.path()).await;

    let (status, note) = sister_ends(dir.path(), Arc::clone(&state.backend)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(note, ended(None));
}

#[tokio::test]
async fn an_ending_by_the_sister_that_stops_partway_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let state = with_sister(dir.path()).await;
    let (admins, cipher) = (Arc::clone(&state.backend), Arc::clone(&state.cipher));
    let busy = Interrupted::new(
        Arc::clone(&state.backend),
        Before::Put,
        ".conf/peers/evil.json",
        async move {
            peer::set_rate_limit_override(admins.as_ref(), &cipher, "evil", Some(7))
                .await
                .unwrap();
        },
    );

    let (status, note) = sister_ends(dir.path(), Arc::new(busy)).await;

    assert_ne!(status, StatusCode::OK);
    let note = note.expect("nothing for the audit trail");
    assert_eq!((note.action.as_str(), note.target.as_str()), ("peer.end_sister", "sis"));
    let detail = note.detail.unwrap();
    assert!(detail.starts_with("incomplete: "), "{detail}");
    assert!(
        detail.ends_with("; sister relationship ended; links reset to browse_only: 1 ('twin'); bans lifted: 1 ('bad')"),
        "{detail}"
    );
}
