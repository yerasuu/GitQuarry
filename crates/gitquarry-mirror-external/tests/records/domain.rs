//! `domain::update` never lets a stored token follow the mirror's URL to
//! another scheme, host or port (#289): such an edit needs a new token, and
//! a refused one leaves the stored record, and where the next sync goes,
//! exactly as they were.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::uid::Uid;
use gitquarry_mirror_external::access::{
    ExternalMirror, ExternalMirrorProvider, ReleaseSyncState, SyncDirection, update_last_synced,
};
use gitquarry_mirror_external::domain::{self, HostChangedTokenRequired};
use gitquarry_mirror_external::engine;
use gitquarry_test_support::{Work, ctx};
use std::sync::{Arc, RwLock};

const OLD_TOKEN: &str = "glpat-OLDSENTINEL1";
const NEW_TOKEN: &str = "glpat-NEWSENTINEL2";
/// `x-access-token:<OLD_TOKEN>` in base64, what git sends once the far side
/// asks for credentials.
const OLD_BASIC: &str = "Basic eC1hY2Nlc3MtdG9rZW46Z2xwYXQtT0xEU0VOVElORUwx";

async fn allow_host(ctx: &AppContext, host: &str) {
    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.push(host.to_string());
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
}

async fn stored_mirror(ctx: &AppContext, uid: &Uid, remote_url: &str) -> ExternalMirror {
    domain::create(
        ctx,
        uid,
        ExternalMirror {
            remote_url: remote_url.to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new(OLD_TOKEN.to_string()),
            provider: ExternalMirrorProvider::GitHub,
            direction: SyncDirection::Bidirectional,
            label: "backup".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

/// Edits the stored mirror's URL (and token, when given) the way a form
/// does: read, change, write back under the read's etag.
async fn edit(ctx: &AppContext, uid: &Uid, id: &str, remote_url: &str, token: Option<&str>) -> anyhow::Result<Cas> {
    let (mut mirror, etag) = domain::get(ctx, uid, id).await.unwrap().unwrap();
    mirror.remote_url = remote_url.to_string();
    if let Some(token) = token {
        mirror.token = gitquarry_mirror_external::publish::MirrorToken::new(token.to_string());
    }
    domain::update(ctx, uid, &mirror, &etag).await
}

#[tokio::test]
async fn a_move_to_another_endpoint_keeping_the_token_is_refused_and_stores_nothing() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = gitquarry_test_support::repo(&ctx, "alice/src").await.uid;
    let original = "https://github.com/acme/demo.git";
    let mirror = stored_mirror(&ctx, &uid, original).await;
    let (_, etag_before) = domain::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();

    // `http://github.com` would be a downgrade too, but the host gate
    // refuses plain http to a built-in forge before the token is looked at.
    let err = edit(&ctx, &uid, &mirror.id, "http://github.com/acme/demo.git", None)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("https"), "{err:#}");
    for moved in [
        "https://gitlab.com/acme/demo.git",
        "https://github.com:8443/acme/demo.git",
    ] {
        let err = edit(&ctx, &uid, &mirror.id, moved, None).await.unwrap_err();
        assert!(
            err.downcast_ref::<HostChangedTokenRequired>().is_some(),
            "{moved}: {err:#}"
        );
        assert!(!format!("{err:#}").contains(OLD_TOKEN), "{err:#}");
    }

    let (stored, etag_after) = domain::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();
    assert_eq!(stored.remote_url, original);
    assert_eq!(stored.token.expose(), OLD_TOKEN);
    assert_eq!(etag_after, etag_before, "a refused edit writes nothing");
}

#[tokio::test]
async fn a_move_to_another_endpoint_with_a_new_token_is_saved() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = gitquarry_test_support::repo(&ctx, "alice/src").await.uid;
    let mirror = stored_mirror(&ctx, &uid, "https://github.com/acme/demo.git").await;

    let cas = edit(
        &ctx,
        &uid,
        &mirror.id,
        "https://gitlab.com/acme/demo.git",
        Some(NEW_TOKEN),
    )
    .await
    .unwrap();
    assert!(matches!(cas, Cas::Ok));
    let (stored, _) = domain::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();
    assert_eq!(stored.remote_url, "https://gitlab.com/acme/demo.git");
    assert_eq!(stored.token.expose(), NEW_TOKEN);
}

/// Same scheme, host and port, however written: the token stays.
#[tokio::test]
async fn a_path_only_change_keeps_the_stored_token() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = gitquarry_test_support::repo(&ctx, "alice/src").await.uid;
    let mirror = stored_mirror(&ctx, &uid, "https://github.com/acme/demo.git").await;

    for same_endpoint in [
        "https://github.com/acme/renamed.git",
        "https://GitHub.com/acme/renamed",
        "https://github.com:443/other/repo.git",
    ] {
        let cas = edit(&ctx, &uid, &mirror.id, same_endpoint, None).await.unwrap();
        assert!(matches!(cas, Cas::Ok), "{same_endpoint}");
        let (stored, _) = domain::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();
        assert_eq!(stored.remote_url, same_endpoint);
        assert_eq!(stored.token.expose(), OLD_TOKEN);
    }
}

/// What each request carried, by the stand-in forge that received it.
type Seen = Arc<RwLock<Vec<(Option<String>, Option<String>)>>>;

async fn record(State(seen): State<Seen>, req: Request) -> Response {
    let headers: &HeaderMap = req.headers();
    let value = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    seen.write()
        .unwrap()
        .push((value(header::AUTHORIZATION.as_str()), value("private-token")));
    // A challenge, so git hands over the credential it was given.
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Basic realm=\"forge\"")],
    )
        .into_response()
}

async fn recording_forge() -> (String, Seen) {
    let seen = Seen::default();
    let app = axum::Router::new().fallback(record).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, seen)
}

/// After a refused move to another port, the sweep still talks to the old
/// endpoint only, with the old token, both through git and the forge API.
#[tokio::test]
async fn after_a_refused_edit_the_sync_still_goes_to_the_old_endpoint() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let repo = gitquarry_test_support::repo(&ctx, "alice/src").await;
    let work = Work::new().await;
    work.commit(&[("f.txt", "main\n")], "main\n").await;
    work.push(&repo, "refs/heads/main").await;
    allow_host(&ctx, "http://127.0.0.1").await;

    let (old_base, old_seen) = recording_forge().await;
    let (new_base, new_seen) = recording_forge().await;
    let mirror = domain::create(
        &ctx,
        &repo.uid,
        ExternalMirror {
            remote_url: format!("{old_base}/acme/demo"),
            token: gitquarry_mirror_external::publish::MirrorToken::new(OLD_TOKEN.to_string()),
            provider: ExternalMirrorProvider::GitLab,
            direction: SyncDirection::Bidirectional,
            enabled: true,
            sync_merge_requests: true,
            label: "backup".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let err = edit(&ctx, &repo.uid, &mirror.id, &format!("{new_base}/acme/demo"), None)
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<HostChangedTokenRequired>().is_some(), "{err:#}");

    engine::sync_repo_mirrors(&ctx, &repo, engine::SyncTrigger::Sweep)
        .await
        .unwrap();

    assert!(new_seen.read().unwrap().is_empty(), "the new endpoint was contacted");
    let old_seen = old_seen.read().unwrap();
    assert!(
        old_seen.iter().any(|(basic, _)| basic.as_deref() == Some(OLD_BASIC)),
        "git never sent the old token to the old endpoint: {old_seen:?}"
    );
    assert!(
        old_seen.iter().any(|(_, api)| api.as_deref() == Some(OLD_TOKEN)),
        "the forge API never got the old token: {old_seen:?}"
    );
}

#[tokio::test]
async fn pointing_a_mirror_at_another_repo_forgets_what_was_synced_with_the_old_one() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = gitquarry_test_support::repo(&ctx, "alice/src").await.uid;
    let original = "https://github.com/acme/demo.git";
    let mirror = stored_mirror(&ctx, &uid, original).await;
    update_last_synced(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &uid,
        &mirror.id,
        "refs/heads/main",
        &"a".repeat(40),
    )
    .await
    .unwrap();

    let _ = edit(&ctx, &uid, &mirror.id, original, None).await.unwrap();
    let (kept, _etag) = domain::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();
    assert_eq!(kept.last_synced.len(), 1);
    assert_eq!(kept.ref_status.len(), 1);

    let _ = edit(&ctx, &uid, &mirror.id, "https://github.com/acme/other.git", None)
        .await
        .unwrap();
    let (moved, _etag) = domain::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();
    assert!(moved.last_synced.is_empty(), "{:?}", moved.last_synced);
    assert!(moved.ref_status.is_empty(), "{:?}", moved.ref_status);
}

/// Whatever is learnt from a remote belongs in here: kept past a new URL, it would
/// be taken for the new remote's.
#[tokio::test]
async fn a_new_url_starts_the_mirror_over_every_time() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = gitquarry_test_support::repo(&ctx, "alice/src").await.uid;
    let original = "https://github.com/acme/demo.git";
    let mirror = stored_mirror(&ctx, &uid, original).await;
    let (mut learnt, etag) = domain::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();
    learnt.release_status.insert("v1".to_string(), ReleaseSyncState::InSync);
    learnt.release_asset_status.insert("v1".to_string(), Default::default());
    learnt.release_list_etag = Some("etag".to_string());
    learnt.mr_export_failures.insert(1, 5);
    learnt.mr_discovery_cursor = "2026-01-01T00:00:00Z".to_string();
    learnt.last_error = Some("unreachable".to_string());
    learnt.remote_generation = "of the caller".to_string();
    let _ = domain::update(&ctx, &uid, &learnt, &etag).await.unwrap();
    let (stored, _etag) = domain::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();
    assert_eq!(
        stored.mr_export_failures.len(),
        1,
        "an edit that keeps the URL forgets nothing"
    );
    assert_eq!(stored.remote_key(), mirror.id);

    let mut seen = std::collections::BTreeSet::from([mirror.id.clone()]);
    for url in [
        "https://github.com/acme/other.git",
        original,
        "https://github.com/acme/other.git",
    ] {
        let _ = edit(&ctx, &uid, &mirror.id, url, None).await.unwrap();
        let (moved, _etag) = domain::get(&ctx, &uid, &mirror.id).await.unwrap().unwrap();
        assert!(moved.release_status.is_empty() && moved.release_asset_status.is_empty());
        assert_eq!(moved.release_list_etag, None);
        assert!(moved.mr_export_failures.is_empty());
        assert_eq!(moved.mr_discovery_cursor, "");
        assert_eq!(moved.last_error, None);
        assert!(
            seen.insert(moved.remote_key()),
            "the links of an earlier remote are read again"
        );
    }
}
