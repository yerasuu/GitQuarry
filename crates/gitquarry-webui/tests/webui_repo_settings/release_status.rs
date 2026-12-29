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
use gitquarry_test_support::PASSWORD;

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
    let _ = access::set_external_mirror(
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
    let _ = access::set_external_mirror(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, other, etag.as_deref())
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
                ("reauth", PASSWORD),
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
        ("reauth", PASSWORD),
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
                ("reauth", PASSWORD),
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
    let _ = access::set_external_mirror(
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

/// The texts are the ones `releases` stores, read back by its own parser, so
/// a reworded constant there fails here instead of showing English.
#[tokio::test]
async fn a_skipped_release_says_which_kind_and_why_in_the_page_language() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, true).await;
    let skipped = |text: &str| ReleaseSyncState::Skipped(text.to_string());
    set_status(
        &gq,
        &mirror,
        &[
            ("v1", skipped("changed on both sides since the last sync")),
            (
                "v2",
                skipped("deleted on one side and changed on the other since the last sync"),
            ),
            ("v3", skipped("tag not synced on both sides")),
            ("v4", skipped("the forge refuses to delete this release (immutable)")),
            ("v5", skipped("the mirror's direction does not push")),
            ("v6", skipped("a text of some older version")),
        ],
    )
    .await;
    let uid = gq.resolved().await.uid;
    let (mut current, etag) = access::get_external_mirror(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, &mirror.id)
        .await
        .unwrap();
    let current = current.as_mut().unwrap();
    current.release_asset_status.insert(
        "v1".to_string(),
        [
            (
                "a.bin".to_string(),
                skipped("the forge refuses to add, replace or delete this asset (immutable)"),
            ),
            (
                "b.bin".to_string(),
                skipped("asset changed on both sides since the last sync"),
            ),
            (
                "c.bin".to_string(),
                skipped("importing the asset would exceed the owner's storage quota"),
            ),
        ]
        .into(),
    );
    let _ = access::set_external_mirror(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &uid,
        current,
        etag.as_deref(),
    )
    .await
    .unwrap();

    let root = gq.login("root").await;
    let spanish = Session {
        cookie: format!("{}; locale=es", root.cookie),
        csrf: root.csrf.clone(),
    };
    let html = gq.get(&settings_url("settings_mirrors"), Some(&spanish)).await.body;
    for (tag, state) in [
        ("v1", "conflict"),
        ("v2", "conflict"),
        ("v3", "tag_not_synced"),
        ("v4", "immutable"),
        ("v5", "skipped"),
        ("v6", "skipped"),
    ] {
        assert!(
            html.contains(&format!(r#"data-tag="{tag}" data-state="{state}""#)),
            "{tag}: {html}"
        );
    }
    for (asset, state) in [("a.bin", "immutable"), ("b.bin", "conflict"), ("c.bin", "skipped")] {
        assert!(
            html.contains(&format!(r#"data-asset="{asset}" data-state="{state}""#)),
            "{asset}: {html}"
        );
    }
    for text in [
        "cambió en los dos lados desde la última sincronización",
        "borrado en un lado y cambiado en el otro",
        "el tag no está sincronizado en los dos lados",
        "tag sin sincronizar",
        "lo tiene como inmutable",
        "la dirección del mirror no permite escribir en el remoto",
        "cuota de almacenamiento del propietario",
        "a text of some older version",
    ] {
        assert!(html.contains(text), "{text}: {html}");
    }
    assert!(!html.contains("changed on both sides"), "{html}");
}

#[tokio::test]
async fn a_release_page_names_its_mirrors_only_to_who_may_manage_them() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, true).await;
    let resolved = gq.resolved().await;
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("f.txt", "one\n")], "one").await;
    work.push(&resolved, "refs/heads/main").await;
    for tag in ["v1", "v2"] {
        let release = gitquarry_core::storage::remote::ReleaseMeta {
            tag: tag.to_string(),
            title: format!("Release {tag}"),
            ..Default::default()
        };
        let _ = resolved.remote.put_release(&release, None).await.unwrap();
    }
    // Synced on both sides; `v2` only ever failed.
    link(&gq, &mirror, "v2", Some("boom"), 0).await;
    merge_release_link(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &resolved.uid,
        &mirror.id,
        "v1",
        |l: &mut ExternalReleaseLink| {
            l.tag = "v1".to_string();
            l.local_digest = "a".to_string();
            l.remote_digest = "b".to_string();
        },
    )
    .await
    .unwrap();
    gq.user_with_perm("mona", gitquarry_core::auth::entities::Permission::Maintainer)
        .await;
    let (alice, mona, root) = (gq.login("alice").await, gq.login("mona").await, gq.login("root").await);

    let url = |tag: &str| format!("/{REPO}?view=release&tag={tag}");
    let owner = gq.get(&url("v1"), Some(&alice)).await;
    assert_eq!(owner.status, StatusCode::OK, "{}", owner.body);
    assert!(owner.body.contains(r#"id="release-mirrors""#), "{}", owner.body);
    assert!(owner.body.contains("backup"), "{}", owner.body);
    assert!(!owner.body.contains("view=settings_mirrors"), "{}", owner.body);
    let admin = gq.get(&url("v1"), Some(&root)).await;
    assert!(
        admin.body.contains("view=settings_mirrors") && admin.body.contains("backup"),
        "{}",
        admin.body
    );
    assert!(!gq.get(&url("v2"), Some(&alice)).await.body.contains("release-mirrors"));
    for session in [None, Some(&mona)] {
        let page = gq.get(&url("v1"), session).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(!page.body.contains("release-mirrors"), "{}", page.body);
        assert!(!page.body.contains("backup"), "{}", page.body);
    }
}

/// The stored value and the form's stay `codeberg`: only the label says that
/// any Gitea or Forgejo host is meant.
#[tokio::test]
async fn the_gitea_provider_is_not_labelled_as_codeberg_alone() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, false).await;
    let uid = gq.resolved().await.uid;
    let (current, etag) = access::get_external_mirror(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, &mirror.id)
        .await
        .unwrap();
    let mut current = current.unwrap();
    current.provider = ExternalMirrorProvider::Codeberg;
    let _ = access::set_external_mirror(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &uid,
        &current,
        etag.as_deref(),
    )
    .await
    .unwrap();
    let html = page(&gq).await;
    assert!(
        html.contains(r#"<option value="codeberg" selected>Gitea/Forgejo (Codeberg)</option>"#),
        "{html}"
    );
    // The two forms (new and edit) and the mirror's own row.
    assert_eq!(html.matches("Gitea/Forgejo (Codeberg)").count(), 3, "{html}");
}
