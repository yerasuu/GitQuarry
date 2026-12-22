//! The release sync block of the mirrors tab: the checkbox only where the
//! provider has a release API (and refused server-side otherwise), the
//! per-release status with its redacted error and retry time, CSRF-bound
//! and no token in the page.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_mirror_external::access::{
    self, ExternalMirror, ExternalMirrorProvider, ReleaseSyncState, SyncDirection,
};
use gitquarry_mirror_external::release_link::{ExternalReleaseLink, merge_release_link};
use gitquarry_mirror_external::releases::OMITTED_KEY;

const SENTINEL: &str = "ghp_SENTINEL_TOKEN_12345";
const FAR_FUTURE: u64 = 4_102_444_800;

async fn seed(gq: &Instance, sync_releases: bool) -> ExternalMirror {
    let uid = gq.resolved().await.uid;
    gitquarry_mirror_external::domain::create(
        &gq.ctx,
        &uid,
        ExternalMirror {
            remote_url: "https://github.com/acme/demo.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new(SENTINEL.to_string()),
            provider: ExternalMirrorProvider::GitHub,
            direction: SyncDirection::Bidirectional,
            enabled: true,
            label: "backup".to_string(),
            sync_releases,
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn page(gq: &Instance) -> String {
    let root = gq.login("root").await;
    let page = gq.get(&settings_url("settings_mirrors"), Some(&root)).await;
    assert_eq!(page.status, StatusCode::OK);
    page.body
}

async fn stored(gq: &Instance, id: &str) -> ExternalMirror {
    let uid = gq.resolved().await.uid;
    access::get_external_mirror(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, id)
        .await
        .unwrap()
        .0
        .unwrap()
}

async fn set_status(gq: &Instance, mirror: &ExternalMirror, status: &[(&str, ReleaseSyncState)]) {
    let uid = gq.resolved().await.uid;
    let (mut current, etag) = access::get_external_mirror(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, &mirror.id)
        .await
        .unwrap();
    let current = current.as_mut().unwrap();
    current.release_status = status.iter().map(|(t, s)| (t.to_string(), s.clone())).collect();
    access::set_external_mirror(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &uid,
        current,
        etag.as_deref(),
    )
    .await
    .unwrap();
}

async fn link(gq: &Instance, mirror: &ExternalMirror, tag: &str, error: Option<&str>, retry_after: u64) {
    let uid = gq.resolved().await.uid;
    merge_release_link(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &uid,
        &mirror.id,
        tag,
        |l: &mut ExternalReleaseLink| {
            l.tag = tag.to_string();
            l.last_error = error.map(str::to_string);
            l.retry_after = retry_after;
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn the_checkbox_is_offered_only_for_providers_with_a_release_api() {
    let gq = Instance::new().await;
    let html = page(&gq).await;
    assert!(html.contains(r#"name="sync_releases" value="1""#), "{html}");
    assert!(!html.contains("has no release API"), "{html}");

    let mirror = seed(&gq, false).await;
    let uid = gq.resolved().await.uid;
    let (mut other, etag) = access::get_external_mirror(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, &mirror.id)
        .await
        .unwrap();
    let other = other.as_mut().unwrap();
    other.provider = ExternalMirrorProvider::Other;
    access::set_external_mirror(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, other, etag.as_deref())
        .await
        .unwrap();
    let html = page(&gq).await;
    assert_eq!(html.matches(r#"name="sync_releases""#).count(), 1, "{html}");
    assert!(html.contains("has no release API"), "{html}");
}

#[tokio::test]
async fn a_forged_form_cannot_turn_release_sync_on_for_a_plain_git_host() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let done = gq
        .save(
            &alice,
            &[
                ("conf_action", "add_mirror"),
                ("remote_url", "https://github.com/acme/demo.git"),
                ("token", SENTINEL),
                ("provider", "other"),
                ("direction", "bidirectional"),
                ("sync_releases", "1"),
            ],
        )
        .await;
    assert!(done.body.contains("needs a forge with a release API"), "{}", done.body);
    let uid = gq.resolved().await.uid;
    let mirrors = gitquarry_mirror_external::domain::list_with_etags(&gq.ctx, &uid)
        .await
        .unwrap();
    assert!(mirrors.is_empty());
}

#[tokio::test]
async fn each_release_lists_with_its_state_a_redacted_error_and_its_retry_time() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, true).await;
    let leaked = format!("push to https://user:{SENTINEL}@github.com/acme/demo.git failed, token {SENTINEL}");
    set_status(
        &gq,
        &mirror,
        &[
            ("v1.0", ReleaseSyncState::InSync),
            ("v2.0", ReleaseSyncState::Error(leaked)),
            ("v3.0", ReleaseSyncState::Skipped("only on the forge".to_string())),
        ],
    )
    .await;
    link(&gq, &mirror, "v2.0", Some("boom"), FAR_FUTURE).await;
    link(&gq, &mirror, "v4.0", Some("rate limited"), FAR_FUTURE).await;

    let html = page(&gq).await;
    let id = &mirror.id;
    assert!(html.contains(&format!(r#"id="mirror-{id}-release-status""#)), "{html}");
    for (tag, state) in [
        ("v1.0", "in_sync"),
        ("v2.0", "error"),
        ("v3.0", "skipped"),
        ("v4.0", "pending"),
    ] {
        assert!(
            html.contains(&format!(r#"data-tag="{tag}" data-state="{state}""#)),
            "{tag}: {html}"
        );
    }
    assert!(html.contains("only on the forge"), "{html}");
    assert!(html.contains("rate limited"), "{html}");
    assert!(html.contains("2100-01-01T00:00:00Z"), "{html}");
    assert!(html.contains("&lt;redacted&gt;"), "{html}");
    assert_eq!(html.matches(SENTINEL).count(), 0, "{html}");
}

#[tokio::test]
async fn a_mirror_without_release_sync_shows_no_status_block() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, false).await;
    let html = page(&gq).await;
    assert!(!html.contains(&format!("mirror-{}-releases", mirror.id)), "{html}");
}

#[tokio::test]
async fn enabling_release_sync_needs_the_csrf_token_and_stores_the_flag() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, false).await;
    let (_, etag) = {
        let uid = gq.resolved().await.uid;
        access::get_external_mirror(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, &mirror.id)
            .await
            .unwrap()
    };
    let etag = etag.unwrap();
    let fields = [
        ("conf_action", "edit_mirror"),
        ("mirror_id", mirror.id.as_str()),
        ("mirror_etag", etag.as_str()),
        ("remote_url", "https://github.com/acme/demo.git"),
        ("provider", "github"),
        ("direction", "bidirectional"),
        ("mirror_enabled", "1"),
        ("sync_releases", "1"),
    ];
    let alice = gq.login("alice").await;
    let forged = Session {
        cookie: alice.cookie.clone(),
        csrf: String::new(),
    };
    assert_eq!(gq.save(&forged, &fields).await.status, StatusCode::BAD_REQUEST);
    assert!(!stored(&gq, &mirror.id).await.sync_releases);

    let done = gq.save(&alice, &fields).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert!(stored(&gq, &mirror.id).await.sync_releases);
}

#[tokio::test]
async fn editing_a_plain_git_host_mirror_cannot_turn_release_sync_on() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, false).await;
    let etag = {
        let uid = gq.resolved().await.uid;
        access::get_external_mirror(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, &mirror.id)
            .await
            .unwrap()
            .1
            .unwrap()
    };
    let alice = gq.login("alice").await;
    let done = gq
        .save(
            &alice,
            &[
                ("conf_action", "edit_mirror"),
                ("mirror_id", mirror.id.as_str()),
                ("mirror_etag", etag.as_str()),
                ("remote_url", "https://github.com/acme/demo.git"),
                ("provider", "other"),
                ("direction", "bidirectional"),
                ("mirror_enabled", "1"),
                ("sync_releases", "1"),
            ],
        )
        .await;
    assert!(done.body.contains("needs a forge with a release API"), "{}", done.body);
    let stored = stored(&gq, &mirror.id).await;
    assert!(!stored.sync_releases);
    assert_eq!(stored.provider, ExternalMirrorProvider::GitHub);
}

#[tokio::test]
async fn assets_not_in_sync_list_under_their_release_with_escaped_names_and_a_localized_summary() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, true).await;
    set_status(&gq, &mirror, &[("v1.0", ReleaseSyncState::InSync)]).await;
    let uid = gq.resolved().await.uid;
    let (mut current, etag) = access::get_external_mirror(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, &mirror.id)
        .await
        .unwrap();
    let current = current.as_mut().unwrap();
    let leaked = format!("upload failed with token {SENTINEL} <b>x</b>");
    current.release_asset_status.insert(
        "v1.0".to_string(),
        [
            ("<img src=x>.zip".to_string(), ReleaseSyncState::Error(leaked)),
            (
                "big.tar".to_string(),
                ReleaseSyncState::Skipped("over quota".to_string()),
            ),
            (
                OMITTED_KEY.to_string(),
                ReleaseSyncState::Skipped("7 more assets are waiting".to_string()),
            ),
        ]
        .into(),
    );
    access::set_external_mirror(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &uid,
        current,
        etag.as_deref(),
    )
    .await
    .unwrap();

    let html = page(&gq).await;
    let id = &mirror.id;
    assert!(
        html.contains(&format!(r#"id="mirror-{id}-asset-status-76312e30""#)),
        "{html}"
    );
    assert!(html.contains(r#"data-asset="big.tar" data-state="skipped""#), "{html}");
    assert!(
        html.contains(r#"data-asset="&lt;img src=x&gt;.zip" data-state="error""#),
        "{html}"
    );
    assert!(html.contains("over quota"), "{html}");
    assert!(html.contains("&lt;b&gt;x&lt;/b&gt;"), "{html}");
    assert!(!html.contains("<img src=x>"), "{html}");
    assert_eq!(html.matches(SENTINEL).count(), 0, "{html}");
    assert!(
        html.contains("More assets are not in sync and are not listed."),
        "{html}"
    );
    assert!(!html.contains("7 more assets are waiting"), "{html}");
    assert!(!html.contains(r#"data-asset="""#), "{html}");
}
