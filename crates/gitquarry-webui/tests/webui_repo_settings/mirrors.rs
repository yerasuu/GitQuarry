//! The external-mirrors section. A mirror's token is a live credential for
//! a third-party forge, typed by the user: no response ever carries it back,
//! not even the one to the save that set it.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::storage::Cas;
use gitquarry_mirror_external::access::{
    self, ExternalMirror, ExternalMirrorProvider, ExternalPrLink, RefSyncStatus, SyncDirection,
};
use gitquarry_mirror_external::notice::{Listed, SyncNotice};
use gitquarry_test_support::PASSWORD;

fn sample_mirror() -> ExternalMirror {
    ExternalMirror {
        remote_url: "https://github.com/acme/demo.git".to_string(),
        token: gitquarry_mirror_external::publish::MirrorToken::new("ghp_secret".to_string()),
        provider: ExternalMirrorProvider::GitHub,
        direction: SyncDirection::Bidirectional,
        enabled: true,
        label: "backup".to_string(),
        ..Default::default()
    }
}

async fn seed(gq: &Instance, mirror: ExternalMirror) -> ExternalMirror {
    let uid = gq.resolved().await.uid;
    gitquarry_mirror_external::domain::create(&gq.ctx, &uid, mirror)
        .await
        .unwrap()
}

async fn mirrors_page(gq: &Instance) -> String {
    let root = gq.login("root").await;
    let page = gq.get(&settings_url("settings_mirrors"), Some(&root)).await;
    assert_eq!(page.status, StatusCode::OK);
    page.body
}

#[tokio::test]
async fn empty_list_shows_hint_and_an_empty_add_form() {
    let gq = Instance::new().await;
    let html = mirrors_page(&gq).await;
    assert!(html.contains("no mirrors configured yet"), "{html}");
    assert!(html.contains(r#"value="add_mirror""#), "{html}");
    assert!(html.contains(r#"name="branch_patterns" value="""#), "{html}");
}

#[tokio::test]
async fn lists_a_mirror_row_with_its_actions_and_never_its_token() {
    let gq = Instance::new().await;
    seed(&gq, sample_mirror()).await;
    let html = mirrors_page(&gq).await;
    assert!(html.contains("backup"), "{html}");
    assert!(html.contains("GitHub"), "{html}");
    assert!(html.contains(r#"value="sync_mirror_now""#), "{html}");
    assert!(html.contains(r#"value="delete_mirror""#), "{html}");
    assert!(html.contains(r#"value="edit_mirror""#), "{html}");
    assert!(!html.contains("ghp_secret"), "{html}");
}

#[tokio::test]
async fn both_mirror_pages_say_that_a_backups_replica_does_not_sync_on_its_own() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let pages = async || {
        let mut noticed = Vec::new();
        for view in ["settings_mirrors", "settings_publish", "settings_topics"] {
            let page = gq.get(&settings_url(view), Some(&root)).await;
            assert_eq!(page.status, StatusCode::OK);
            noticed.push(page.body.contains(replica_mark::KEY));
        }
        noticed
    };
    assert_eq!(pages().await, [false; 3]);

    let mark = gq.ctx.backend.put_cas(replica_mark::KEY, b"mark".to_vec(), None);
    assert_eq!(mark.await.unwrap(), Cas::Ok);

    assert_eq!(pages().await, [true, true, false]);
    // The page that answers a form keeps saying it.
    let refused = gq
        .save(
            &root,
            &[
                ("conf_action", "add_mirror"),
                ("reauth", PASSWORD),
                ("remote_url", "nope"),
            ],
        )
        .await;
    assert!(refused.body.contains("flash-err"), "{}", refused.body);
    assert!(refused.body.contains(replica_mark::KEY), "{}", refused.body);
}

const SENTINEL: &str = "ghp_SENTINEL_TOKEN_12345";
const ROTATED: &str = "ghp_SENTINEL_ROTATED_67890";

async fn edit_token(gq: &Instance, root: &Session, id: &str, etag: &str, token: &str) -> Page {
    gq.save(
        root,
        &[
            ("conf_action", "edit_mirror"),
            ("reauth", PASSWORD),
            ("mirror_id", id),
            ("mirror_etag", etag),
            ("remote_url", "https://github.com/acme/demo.git"),
            ("token", token),
            ("label", "backup"),
            ("mirror_enabled", "1"),
        ],
    )
    .await
}

/// Every response the tab gives around a token: the add, an edit that
/// rotates it, an edit that keeps it, and the page itself; plus what the
/// audit log recorded for those saves.
#[tokio::test]
async fn a_saved_token_never_comes_back_in_any_response() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let added = gq
        .save(
            &root,
            &[
                ("conf_action", "add_mirror"),
                ("reauth", PASSWORD),
                ("remote_url", "https://github.com/acme/demo.git"),
                ("token", SENTINEL),
                ("label", "backup"),
                ("mirror_enabled", "1"),
            ],
        )
        .await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.body);
    assert!(added.body.contains("token saved."), "{}", added.body);
    assert!(!added.body.contains(SENTINEL), "{}", added.body);

    let uid = gq.resolved().await.uid;
    let mirrors = gitquarry_mirror_external::domain::list_with_etags(&gq.ctx, &uid)
        .await
        .unwrap();
    let [(mirror, etag)] = mirrors.as_slice() else {
        panic!("one mirror expected, got {}", mirrors.len());
    };
    assert_eq!(mirror.token.expose(), SENTINEL);

    let rotated = edit_token(&gq, &root, &mirror.id, etag, ROTATED).await;
    assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.body);
    assert!(rotated.body.contains("token saved."), "{}", rotated.body);

    let (_, etag) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &mirror.id)
        .await
        .unwrap()
        .unwrap();
    let kept = edit_token(&gq, &root, &mirror.id, &etag, "").await;
    assert_eq!(kept.status, StatusCode::OK, "{}", kept.body);
    assert!(!kept.body.contains("token saved."), "{}", kept.body);

    let page = mirrors_page(&gq).await;
    for body in [&rotated.body, &kept.body, &page] {
        assert!(!body.contains(SENTINEL), "{body}");
        assert!(!body.contains(ROTATED), "{body}");
    }
    let (stored, _) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &mirror.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.token.expose(), ROTATED);

    let audit = gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap();
    assert!(audit.iter().any(|e| e.action == "mirror.edit"), "{audit:?}");
    let audit = format!("{audit:?}");
    assert!(!audit.contains(SENTINEL), "{audit}");
    assert!(!audit.contains(ROTATED), "{audit}");
}

/// A token pasted into the URL is refused, and the refusal doesn't quote it.
#[tokio::test]
async fn a_url_carrying_a_credential_is_refused_without_echoing_it() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let url = format!("https://x-access-token:{SENTINEL}@github.com/acme/demo.git");
    for remote_url in [
        url.as_str(),
        &format!("https://{SENTINEL}@github.com:443/acme/demo.git"),
        &format!("ssh://{SENTINEL}@github.com/acme/demo.git"),
    ] {
        let saved = gq
            .save(
                &root,
                &[
                    ("conf_action", "add_mirror"),
                    ("reauth", PASSWORD),
                    ("remote_url", remote_url),
                    ("token", "ghp_other"),
                    ("label", "backup"),
                ],
            )
            .await;
        let body = saved.body.to_ascii_lowercase();
        assert!(!body.contains(&SENTINEL.to_ascii_lowercase()), "{body}");
    }
    let uid = gq.resolved().await.uid;
    assert!(
        gitquarry_mirror_external::domain::list(&gq.ctx, &uid)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A sync error that quotes the token, in a URL or bare, is stored and
/// shown without it.
#[tokio::test]
async fn a_failure_quoting_the_token_renders_without_it() {
    let gq = Instance::new().await;
    let mirror = seed(
        &gq,
        ExternalMirror {
            token: gitquarry_mirror_external::publish::MirrorToken::new(SENTINEL.to_string()),
            ..sample_mirror()
        },
    )
    .await;
    let uid = gq.resolved().await.uid;
    let echoed = format!("remote: bad credential {SENTINEL} for https://x-access-token:{SENTINEL}@github.com/acme");
    access::set_mirror_error(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &uid,
        &mirror.id,
        Some(echoed.clone()),
    )
    .await
    .unwrap();
    access::set_ref_status(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &uid,
        &mirror.id,
        "refs/heads/main",
        RefSyncStatus::Error(echoed),
    )
    .await
    .unwrap();
    let html = mirrors_page(&gq).await;
    assert!(html.contains("sync failed"), "{html}");
    assert!(html.contains("bad credential"), "{html}");
    assert!(!html.contains(SENTINEL), "{html}");
}

/// A blank token on an edit keeps the stored one, so there's nothing new
/// to show.
#[tokio::test]
async fn an_edit_that_keeps_the_token_shows_none() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, sample_mirror()).await;
    let uid = gq.resolved().await.uid;
    let (_, etag) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &mirror.id)
        .await
        .unwrap()
        .unwrap();
    let root = gq.login("root").await;
    let saved = gq
        .save(
            &root,
            &[
                ("conf_action", "edit_mirror"),
                ("reauth", PASSWORD),
                ("mirror_id", &mirror.id),
                ("mirror_etag", &etag),
                ("remote_url", "https://github.com/acme/demo.git"),
                ("token", ""),
                ("label", "renamed"),
            ],
        )
        .await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    assert!(saved.body.contains("renamed"), "{}", saved.body);
    assert!(!saved.body.contains("ghp_secret"), "{}", saved.body);
    let (stored, _) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &mirror.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.token.expose(), "ghp_secret");
}

#[tokio::test]
async fn edit_form_prefills_branch_patterns_as_comma_separated() {
    let gq = Instance::new().await;
    seed(
        &gq,
        ExternalMirror {
            branch_patterns: std::collections::BTreeSet::from(["main".to_string(), "release/*".to_string()]),
            ..sample_mirror()
        },
    )
    .await;
    let html = mirrors_page(&gq).await;
    assert!(
        html.contains(r#"name="branch_patterns" value="main, release/*""#),
        "{html}"
    );
}

/// The edit's CAS guard has to be what the browser loaded, or a concurrent
/// edit landing in between would go unnoticed.
#[tokio::test]
async fn edit_form_carries_the_mirrors_real_etag_as_its_cas_guard() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, sample_mirror()).await;
    let uid = gq.resolved().await.uid;
    let (_, etag) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &mirror.id)
        .await
        .unwrap()
        .unwrap();
    let html = mirrors_page(&gq).await;
    assert!(
        html.contains(&format!(r#"name="mirror_etag" value="{etag}""#)),
        "{html}"
    );
}

#[tokio::test]
async fn ref_status_pills_render_each_ref_with_its_own_status() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, sample_mirror()).await;
    let uid = gq.resolved().await.uid;
    for (ref_name, status) in [
        ("refs/heads/main", RefSyncStatus::InSync),
        ("refs/heads/dev", RefSyncStatus::Diverged),
    ] {
        access::set_ref_status(
            gq.ctx.backend().as_ref(),
            &gq.ctx.cipher,
            &uid,
            &mirror.id,
            ref_name,
            status,
        )
        .await
        .unwrap();
    }
    let html = mirrors_page(&gq).await;
    assert!(html.contains("refs/heads/main"), "{html}");
    assert!(html.contains("in sync"), "{html}");
    assert!(html.contains("refs/heads/dev"), "{html}");
    assert!(html.contains("diverged"), "{html}");
}

#[tokio::test]
async fn a_whole_mirror_failure_shows_with_its_message_in_the_tooltip() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, sample_mirror()).await;
    let uid = gq.resolved().await.uid;
    access::set_mirror_error(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &uid,
        &mirror.id,
        Some("couldn't reach the remote".to_string()),
    )
    .await
    .unwrap();
    let html = mirrors_page(&gq).await;
    assert!(html.contains("sync failed"), "{html}");
    assert!(html.contains(r#"title="couldn't reach the remote""#), "{html}");
    // The "nothing synced yet" dash is for a mirror with no status at all,
    // not one that just failed outright.
    assert!(!html.contains("<em>—</em>"), "{html}");
}

#[tokio::test]
async fn a_whole_mirror_failure_is_spelled_out_beside_its_badge() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, sample_mirror()).await;
    let uid = gq.resolved().await.uid;
    let error = "this repo uses sha256 object format and GitHub only accepts sha1";
    access::set_mirror_error(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &uid,
        &mirror.id,
        Some(error.to_string()),
    )
    .await
    .unwrap();
    let html = mirrors_page(&gq).await;
    assert!(
        html.contains(&format!(r#"<span class="muted">{error}</span>"#)),
        "{html}"
    );
}

#[tokio::test]
async fn linked_prs_show_only_for_a_mirror_with_mr_sync_on() {
    let gq = Instance::new().await;
    let synced = seed(
        &gq,
        ExternalMirror {
            sync_merge_requests: true,
            ..sample_mirror()
        },
    )
    .await;
    let uid = gq.resolved().await.uid;
    let link = ExternalPrLink {
        local_number: 3,
        external_number: 7,
        remote_updated_cursor: "2024-01-01T00:00:00Z".to_string(),
        ..Default::default()
    };
    let _ = access::put_mr_link(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, &synced.id, &link, None)
        .await
        .unwrap();
    let html = mirrors_page(&gq).await;
    assert!(html.contains("linked merge requests"), "{html}");
    assert!(html.contains("<td>!3</td><td>#7</td>"), "{html}");

    let gq = Instance::new().await;
    let gitlab = seed(
        &gq,
        ExternalMirror {
            provider: ExternalMirrorProvider::GitLab,
            sync_merge_requests: true,
            ..sample_mirror()
        },
    )
    .await;
    let uid = gq.resolved().await.uid;
    let _ = access::put_mr_link(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &uid, &gitlab.id, &link, None)
        .await
        .unwrap();
    let html = mirrors_page(&gq).await;
    assert!(html.contains("<td>!3</td><td>!7</td>"), "{html}");

    let gq = Instance::new().await;
    seed(&gq, sample_mirror()).await;
    let html = mirrors_page(&gq).await;
    assert!(!html.contains("linked merge requests"), "{html}");
}

async fn edit_url(gq: &Instance, root: &Session, id: &str, remote_url: &str, token: &str) -> Page {
    let uid = gq.resolved().await.uid;
    let (_, etag) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, id)
        .await
        .unwrap()
        .unwrap();
    gq.save(
        root,
        &[
            ("conf_action", "edit_mirror"),
            ("reauth", PASSWORD),
            ("mirror_id", id),
            ("mirror_etag", &etag),
            ("remote_url", remote_url),
            ("token", token),
            ("label", "backup"),
            ("mirror_enabled", "1"),
        ],
    )
    .await
}

/// #289: moving the URL to another host, scheme or port with the token
/// left blank would send the stored credential there; the save is refused
/// with a flash and nothing changes.
#[tokio::test]
async fn a_move_to_another_endpoint_with_a_blank_token_is_refused() {
    let gq = Instance::new().await;
    let mirror = seed(
        &gq,
        ExternalMirror {
            token: gitquarry_mirror_external::publish::MirrorToken::new(SENTINEL.to_string()),
            ..sample_mirror()
        },
    )
    .await;
    let root = gq.login("root").await;
    // The http downgrade is refused by the host gate, before the token is
    // looked at: plain http to a built-in forge is never allowed.
    let saved = edit_url(&gq, &root, &mirror.id, "http://github.com/acme/demo.git", "").await;
    assert!(saved.body.contains("flash-err"), "{}", saved.body);
    assert!(!saved.body.contains(SENTINEL), "{}", saved.body);
    for moved in [
        "https://gitlab.com/acme/demo.git",
        "https://github.com:8443/acme/demo.git",
    ] {
        let saved = edit_url(&gq, &root, &mirror.id, moved, "").await;
        assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
        assert!(saved.body.contains("flash-err"), "{moved}: {}", saved.body);
        assert!(
            saved.body.contains("the host changed: type the token again"),
            "{moved}: {}",
            saved.body
        );
        assert!(!saved.body.contains(SENTINEL), "{}", saved.body);
    }
    let uid = gq.resolved().await.uid;
    let (stored, _) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &mirror.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.remote_url, "https://github.com/acme/demo.git");
    assert_eq!(stored.token.expose(), SENTINEL);
}

#[tokio::test]
async fn a_move_to_another_host_with_a_new_token_is_saved() {
    let gq = Instance::new().await;
    let mirror = seed(
        &gq,
        ExternalMirror {
            token: gitquarry_mirror_external::publish::MirrorToken::new(SENTINEL.to_string()),
            ..sample_mirror()
        },
    )
    .await;
    let root = gq.login("root").await;
    let saved = edit_url(&gq, &root, &mirror.id, "https://gitlab.com/acme/demo.git", ROTATED).await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    assert!(saved.body.contains("token saved."), "{}", saved.body);
    assert!(!saved.body.contains(SENTINEL), "{}", saved.body);
    assert!(!saved.body.contains(ROTATED), "{}", saved.body);
    let uid = gq.resolved().await.uid;
    let (stored, _) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &mirror.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.remote_url, "https://gitlab.com/acme/demo.git");
    assert_eq!(stored.token.expose(), ROTATED);
}

#[tokio::test]
async fn a_path_only_change_with_a_blank_token_keeps_it() {
    let gq = Instance::new().await;
    let mirror = seed(
        &gq,
        ExternalMirror {
            token: gitquarry_mirror_external::publish::MirrorToken::new(SENTINEL.to_string()),
            ..sample_mirror()
        },
    )
    .await;
    let root = gq.login("root").await;
    let saved = edit_url(&gq, &root, &mirror.id, "https://github.com/acme/renamed.git", "").await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    assert!(!saved.body.contains("flash-err"), "{}", saved.body);
    assert!(!saved.body.contains(SENTINEL), "{}", saved.body);
    let uid = gq.resolved().await.uid;
    let (stored, _) = gitquarry_mirror_external::domain::get(&gq.ctx, &uid, &mirror.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.remote_url, "https://github.com/acme/renamed.git");
    assert_eq!(stored.token.expose(), SENTINEL);
}

#[tokio::test]
async fn the_edit_form_says_a_new_host_needs_the_token_again() {
    let gq = Instance::new().await;
    let html = mirrors_page(&gq).await;
    assert!(!html.contains("requires typing the token again"), "{html}");
    seed(&gq, sample_mirror()).await;
    let html = mirrors_page(&gq).await;
    assert!(
        html.contains("changing the URL&#x27;s host, scheme or port requires typing the token again")
            || html.contains("changing the URL's host, scheme or port requires typing the token again"),
        "{html}"
    );
}

#[tokio::test]
async fn a_mirror_with_no_label_is_listed_by_its_remote() {
    let gq = Instance::new().await;
    seed(
        &gq,
        ExternalMirror {
            label: String::new(),
            ..sample_mirror()
        },
    )
    .await;
    let html = mirrors_page(&gq).await;
    assert!(html.contains("<td>github.com/acme/demo</td>"), "{html}");
    assert!(html.contains(r#"name="label" value="""#), "{html}");
}

/// Writes the mirror's record past the form, which only takes a real forge's
/// URL.
async fn store(gq: &Instance, mirror: &ExternalMirror) {
    let mirrors = s3db::Collection::new_owned(format!("repos/{}/mirrors", gq.resolved().await.uid));
    let backend = gq.ctx.backend();
    let (_, etag) = mirrors
        .get::<ExternalMirror>(backend.as_ref(), &gq.ctx.cipher, &mirror.id)
        .await
        .unwrap();
    let cas = mirrors
        .put(backend.as_ref(), &gq.ctx.cipher, &mirror.id, mirror, etag.as_deref())
        .await
        .unwrap();
    assert_eq!(cas, gitquarry_core::storage::Cas::Ok);
}

#[tokio::test]
async fn saving_and_syncing_a_mirror_answer_in_the_viewers_language() {
    let gq = Instance::new().await;
    let forge = tempfile::tempdir().unwrap();
    gitquarry_test_support::git(forge.path(), &["init", "-q", "--bare"]).await;
    let mirror = seed(&gq, sample_mirror()).await;
    let local = ExternalMirror {
        remote_url: forge.path().to_string_lossy().to_string(),
        ..mirror.clone()
    };
    let mut root = gq.login("root").await;
    let session = root.cookie.clone();
    for (locale, updated, synced) in [
        ("en", "mirror updated.", "sync triggered."),
        ("es", "espejo actualizado.", "sincronización lanzada."),
    ] {
        root.cookie = format!("{session}; locale={locale}");

        store(&gq, &mirror).await;
        let page = edit_url(&gq, &root, &mirror.id, &mirror.remote_url, "").await;
        assert!(page.body.contains(updated), "{locale}: {}", page.body);

        store(&gq, &local).await;
        let sync = [
            ("conf_action", "sync_mirror_now"),
            ("reauth", PASSWORD),
            ("mirror_id", mirror.id.as_str()),
        ];
        let page = gq.save(&root, &sync).await;
        assert!(page.body.contains(synced), "{locale}: {}", page.body);
    }
}

#[tokio::test]
async fn an_unconfirmed_sync_sends_nothing() {
    let gq = Instance::new().await;
    let forge = tempfile::tempdir().unwrap();
    gitquarry_test_support::git(forge.path(), &["init", "-q", "--bare"]).await;
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("f.txt", "private")], "base").await;
    work.push(&gq.resolved().await, "refs/heads/main").await;
    let mirror = seed(&gq, sample_mirror()).await;
    let local = ExternalMirror {
        remote_url: forge.path().to_string_lossy().to_string(),
        ..mirror
    };
    store(&gq, &local).await;
    let alice = gq.login("alice").await;
    let sync = [("conf_action", "sync_mirror_now"), ("mirror_id", local.id.as_str())];
    let sent = async || gitquarry_test_support::git(forge.path(), &["for-each-ref"]).await;

    let page = gq.save(&alice, &sync).await;
    assert!(page.body.contains("flash-err"), "{}", page.body);
    // As the row's form is sent, which shows the refusal in place.
    let page = gq.save_async(&alice, &sync).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(sent().await, "");

    gq.save_async(&alice, &[&sync[..], &[("reauth", PASSWORD)]].concat())
        .await;
    assert!(sent().await.contains("refs/heads/main"));
}

#[tokio::test]
async fn refs_a_full_record_leaves_out_are_warned_about_in_the_viewers_language() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, sample_mirror()).await;
    let refs = Listed {
        items: vec!["refs/tags/v9".to_string()],
        more: 3,
    };
    store(
        &gq,
        &ExternalMirror {
            last_error: Some("the mirror's record is full".to_string()),
            last_notice: Some(SyncNotice::RefsUnrecorded { refs }),
            ..mirror
        },
    )
    .await;
    let mut root = gq.login("root").await;
    let session = root.cookie.clone();
    for (locale, warning) in [
        ("en", "may come back from the other"),
        ("es", "puede volver desde el otro"),
    ] {
        root.cookie = format!("{session}; locale={locale}");
        let html = gq.get(&settings_url("settings_mirrors"), Some(&root)).await.body;
        assert!(html.contains(warning), "{locale}: {html}");
        assert!(html.contains("refs/tags/v9"), "{locale}: {html}");
    }
}

#[tokio::test]
async fn the_mirror_form_stacks_each_field_under_its_own_label() {
    let gq = Instance::new().await;
    let html = mirrors_page(&gq).await;
    for (name, text) in [
        ("label", "label"),
        ("remote_url", "remote url"),
        ("token", "token"),
        ("provider", "provider"),
        ("direction", "direction"),
        ("branch_patterns", "branch patterns"),
        ("sync_priority", "priority (0-100)"),
    ] {
        let start = format!(r#"<div class="field"><label for="mirror-new-{name}">{text}"#);
        assert!(html.contains(&start), "{name}: {html}");
        assert!(html.contains(&format!(r#"id="mirror-new-{name}""#)), "{name}: {html}");
    }
    assert!(
        html.contains(r#"<div class="field"><label><input type="checkbox" name="mirror_enabled""#),
        "{html}"
    );
}

#[tokio::test]
async fn an_archived_repo_offers_no_sync_and_refuses_one() {
    let gq = Instance::new().await;
    let mirror = seed(&gq, sample_mirror()).await;
    gitquarry_test_support::set_archived(&gq.ctx, &gq.resolved().await, true).await;

    let html = mirrors_page(&gq).await;
    assert!(!html.contains(r#"value="sync_mirror_now""#), "{html}");
    assert!(html.contains(r#"value="delete_mirror""#), "{html}");
    let root = gq.login("root").await;
    let sync = [
        ("conf_action", "sync_mirror_now"),
        ("reauth", PASSWORD),
        ("mirror_id", mirror.id.as_str()),
    ];
    let refused = gq.save(&root, &sync).await;

    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert!(refused.body.contains("unarchive it first"), "{}", refused.body);
}
