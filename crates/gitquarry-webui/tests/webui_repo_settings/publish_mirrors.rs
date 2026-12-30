//! The publish-mirrors section: the entity's form, the dry-run preview,
//! "publish now" and the run log. Repo-owner only, like the external
//! mirrors; only "publish now" pushes.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::Permission;
use gitquarry_mirror_external::publish::log::PublishLog;
use gitquarry_mirror_external::publish::{self, FilterConfig, FilterMode, MirrorToken, PublishMirror, Publisher};
use gitquarry_test_support::store_publish_mirror;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{PASSWORD, Work, git};
use std::sync::Arc;

async fn seed(gq: &Instance) -> PublishMirror {
    let uid = gq.resolved().await.uid;
    let mirror = PublishMirror {
        label: "public".to_string(),
        remote_url: "https://github.com/acme/public.git".to_string(),
        filter: FilterConfig {
            mode: FilterMode::Exclude,
            exclude: vec!["deploy/**".to_string()],
            ..Default::default()
        },
        publish_branches: ["main".to_string()].into(),
        ..Default::default()
    };
    publish::create(&gq.ctx, &uid, mirror).await.unwrap()
}

#[tokio::test]
async fn empty_section_offers_the_allowlist_mode_first() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq.get(&settings_url("settings_publish"), Some(&root)).await;
    assert_eq!(page.status, StatusCode::OK);
    let html = &page.body;
    assert!(html.contains("no publish mirrors yet"), "{html}");
    assert!(html.contains(r#"value="add_publish_mirror""#), "{html}");
    let allowlist = html.find(r#"value="allowlist""#).unwrap();
    let exclude = html.find(r#"value="exclude""#).unwrap();
    assert!(allowlist < exclude, "{html}");
    for action in html.split(r#"name="conf_action" value=""#).skip(1) {
        let action = action.split('"').next().unwrap();
        assert_eq!(action, "add_publish_mirror", "phase 0 offers no other action: {html}");
    }
}

#[tokio::test]
async fn the_owner_adds_one_and_a_maintainer_cannot() {
    let gq = Instance::new().await;
    gq.user_with_perm("maint", Permission::Maintainer).await;
    let fields = [
        ("conf_action", "add_publish_mirror"),
        ("reauth", PASSWORD),
        ("label", "public"),
        ("remote_url", "https://github.com/acme/public.git"),
        ("publish_mode", "allowlist"),
        ("publish_include", "src/**\nLICENSE\n"),
        ("publish_branches", "main, release/*"),
        (
            "publish_identities",
            "ana@internal.corp ana@users.noreply.example.org Ana Pérez",
        ),
    ];

    let maint = gq.login("maint").await;
    let refused = gq.save(&maint, &fields).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);

    let alice = gq.login("alice").await;
    let saved = gq.save(&alice, &fields).await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    let uid = gq.resolved().await.uid;
    let stored = publish::list_with_etags(&gq.ctx, &uid).await.unwrap();
    assert_eq!(stored.len(), 1);
    let mirror = &stored[0].0;
    assert_eq!(mirror.filter.include, ["src/**", "LICENSE"]);
    assert_eq!(mirror.identities[0].name.as_deref(), Some("Ana Pérez"));
    assert!(mirror.publish_branches.contains("release/*"));
}

#[tokio::test]
async fn a_ref_pattern_aimed_at_merge_requests_is_refused_with_a_flash() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .save(
            &root,
            &[
                ("conf_action", "add_publish_mirror"),
                ("reauth", PASSWORD),
                ("remote_url", "https://github.com/acme/public.git"),
                ("publish_branches", "refs/merge-requests/*"),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("flash-err"), "{}", page.body);
    let uid = gq.resolved().await.uid;
    assert!(publish::list_with_etags(&gq.ctx, &uid).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_url_carrying_a_credential_is_not_shown_again() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let fields = [
        ("conf_action", "add_publish_mirror"),
        ("reauth", PASSWORD),
        (
            "remote_url",
            "https://x-access-token:ghp_typed@github.com/acme/public.git",
        ),
        ("label", "typed label"),
    ];
    let page = gq.save(&alice, &fields).await;
    assert!(page.body.contains("flash-err"), "{}", page.body);
    assert!(page.body.contains(r#"value="typed label""#), "{}", page.body);
    assert!(!page.body.contains("ghp_typed"), "{}", page.body);
}

#[tokio::test]
async fn preview_renders_paths_gates_and_the_public_head_escaped() {
    let gq = Instance::new().await;
    let mirror = seed(&gq).await;
    let work = Work::new().await;
    work.commit(
        &[
            ("LICENSE", "SPDX-License-Identifier: MIT\n"),
            ("src/<b>bold</b>.rs", "\n"),
            ("prod.env", "X=1\n"),
        ],
        "start\n",
    )
    .await;
    let head = work.commit(&[("deploy/prod.env", "X=1\n")], "copy the env\n").await;
    let resolved = gq.resolved().await;
    work.push(&resolved, "refs/heads/main").await;
    let manifest_before = resolved.remote.get_manifest().await.unwrap().0.refs;

    let root = gq.login("root").await;
    let page = gq
        .save(
            &root,
            &[
                ("conf_action", "preview_publish_mirror"),
                ("publish_mirror_id", &mirror.id),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let html = &page.body;
    assert!(html.contains("nothing was pushed"), "{html}");
    assert!(html.contains(&head), "private head shown: {html}");
    assert!(html.contains("blocked: a publish run would refuse to start"), "{html}");
    assert!(html.contains("the mirror has no push token"), "{html}");
    assert!(html.contains("blob-set audit"), "{html}");
    assert!(html.contains("deploy/prod.env"), "{html}");
    assert!(html.contains("config: deploy/**: 1"), "{html}");
    assert!(html.contains("<dt>published commits</dt><dd>1</dd>"), "{html}");
    assert!(!html.contains("commits that collapse"), "{html}");
    assert!(html.contains("src/&lt;b&gt;bold&lt;/b&gt;.rs"), "{html}");
    assert!(!html.contains("<b>bold</b>"), "{html}");

    let manifest_after = gq.resolved().await.remote.get_manifest().await.unwrap().0.refs;
    assert_eq!(manifest_before, manifest_after);
}

#[tokio::test]
async fn preview_without_the_csrf_token_is_refused() {
    let gq = Instance::new().await;
    let mirror = seed(&gq).await;
    let root = gq.login("root").await;
    let forged = Session {
        cookie: root.cookie.clone(),
        csrf: String::new(),
    };
    let page = gq
        .save(
            &forged,
            &[
                ("conf_action", "preview_publish_mirror"),
                ("publish_mirror_id", &mirror.id),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST);
}

const TOKEN: &str = "s3cr3t-publish-token";

async fn set_extra_hosts(ctx: &AppContext, hosts: &[&str]) {
    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts = hosts.iter().map(|h| h.to_string()).collect();
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
}

/// A mirror saved while its host was allowed, whose host the instance admin
/// then dropped from the allowlist: "publish now" must stop at the host gate
/// at publish time, without reaching any network.
async fn seed_on_a_host_since_disallowed(gq: &Instance) -> PublishMirror {
    set_extra_hosts(&gq.ctx, &["example.invalid"]).await;
    let uid = gq.resolved().await.uid;
    let mirror = publish::create(
        &gq.ctx,
        &uid,
        PublishMirror {
            label: "public".to_string(),
            remote_url: "https://example.invalid/acme/public.git".to_string(),
            token: MirrorToken::new(TOKEN.to_string()),
            enabled: true,
            publisher: Some(Publisher {
                name: "Acme".to_string(),
                email: "publish@acme.example".to_string(),
            }),
            publish_branches: ["main".to_string()].into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    set_extra_hosts(&gq.ctx, &[]).await;
    mirror
}

#[tokio::test]
async fn publish_now_surfaces_the_error_to_the_click_and_logs_the_run() {
    let gq = Instance::new().await;
    let mirror = seed_on_a_host_since_disallowed(&gq).await;
    let alice = gq.login("alice").await;

    let page = gq
        .save(
            &alice,
            &[
                ("conf_action", "publish_mirror_now"),
                ("reauth", PASSWORD),
                ("publish_mirror_id", &mirror.id),
            ],
        )
        .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let html = &page.body;
    assert!(html.contains("flash-err"), "{html}");
    assert!(
        html.contains("example.invalid"),
        "the host gate's reason reaches the click: {html}"
    );
    assert!(html.contains("last runs (1)"), "{html}");
    assert!(html.contains("blocked"), "{html}");
    assert!(html.contains(r#"value="publish_mirror_now""#), "{html}");
    assert!(!html.contains(TOKEN), "the token is never rendered: {html}");
    let log = publish::log::get(&gq.ctx, &gq.resolved().await.uid, &mirror.id)
        .await
        .unwrap();
    assert!(log.last_error.unwrap().contains("example.invalid"));
}

#[tokio::test]
async fn an_unconfirmed_publish_now_runs_nothing() {
    let gq = Instance::new().await;
    let mirror = seed_on_a_host_since_disallowed(&gq).await;
    let alice = gq.login("alice").await;
    let fields = [
        ("conf_action", "publish_mirror_now"),
        ("publish_mirror_id", mirror.id.as_str()),
    ];

    let page = gq.save(&alice, &fields).await;

    assert!(page.body.contains("flash-err"), "{}", page.body);
    let log = publish::log::get(&gq.ctx, &gq.resolved().await.uid, &mirror.id)
        .await
        .unwrap();
    assert!(log.runs.is_empty(), "{}", page.body);
}

#[tokio::test]
async fn only_the_owner_can_publish_now_and_only_with_the_csrf_token() {
    let gq = Instance::new().await;
    let mirror = seed_on_a_host_since_disallowed(&gq).await;
    gq.user_with_perm("maint", Permission::Maintainer).await;
    let fields = [
        ("conf_action", "publish_mirror_now"),
        ("reauth", PASSWORD),
        ("publish_mirror_id", mirror.id.as_str()),
    ];

    let maint = gq.login("maint").await;
    assert_eq!(gq.save(&maint, &fields).await.status, StatusCode::FORBIDDEN);
    let alice = gq.login("alice").await;
    let forged = Session {
        cookie: alice.cookie.clone(),
        csrf: String::new(),
    };
    assert_eq!(gq.save(&forged, &fields).await.status, StatusCode::BAD_REQUEST);

    let log = publish::log::get(&gq.ctx, &gq.resolved().await.uid, &mirror.id)
        .await
        .unwrap();
    assert!(log.runs.is_empty(), "neither refused click ran anything");
}

#[tokio::test]
async fn an_edit_with_a_blank_token_keeps_the_stored_one() {
    let gq = Instance::new().await;
    let mirror = seed_on_a_host_since_disallowed(&gq).await;
    set_extra_hosts(&gq.ctx, &["example.invalid"]).await;
    let uid = gq.resolved().await.uid;
    let (_, etag) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
    let alice = gq.login("alice").await;

    let page = gq
        .save(
            &alice,
            &[
                ("conf_action", "edit_publish_mirror"),
                ("reauth", PASSWORD),
                ("publish_mirror_id", &mirror.id),
                ("publish_mirror_etag", &etag),
                ("label", "renamed"),
                ("remote_url", "https://example.invalid/acme/public.git"),
                ("token", ""),
                ("publish_run_mode", "snapshot"),
                ("publish_publisher_name", "Acme"),
                ("publish_publisher_email", "publish@acme.example"),
                ("publish_branches", "main"),
            ],
        )
        .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(!page.body.contains(TOKEN), "{}", page.body);
    let (stored, _) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
    assert_eq!(stored.label, "renamed");
    assert_eq!(stored.token.expose(), TOKEN);
    assert!(!stored.enabled, "an unchecked box turns the sweep off");
}

#[tokio::test]
async fn a_rejected_add_comes_back_with_what_was_typed_but_not_the_token() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;

    let page = gq
        .save(
            &root,
            &[
                ("conf_action", "add_publish_mirror"),
                ("reauth", PASSWORD),
                ("label", "typed-label"),
                ("remote_url", "https://github.com/acme/typed.git"),
                ("token", "typed-secret-token"),
                ("publish_branches", "main, dev"),
                ("publish_include", "src/**\nLICENSE"),
                ("publish_identities", "lonely-token-without-a-public-email"),
                ("publish_unmapped", "passthrough"),
                ("mirror_enabled", "1"),
            ],
        )
        .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let html = &page.body;
    assert!(html.contains("flash-err"), "{html}");
    assert!(html.contains(r#"value="typed-label""#), "{html}");
    assert!(html.contains(r#"value="https://github.com/acme/typed.git""#), "{html}");
    assert!(html.contains(r#"value="main, dev""#), "{html}");
    assert!(html.contains("src/**\nLICENSE"), "{html}");
    assert!(html.contains("lonely-token-without-a-public-email"), "{html}");
    assert!(!html.contains("typed-secret-token"), "{html}");
    let uid = gq.resolved().await.uid;
    assert!(publish::list_with_etags(&gq.ctx, &uid).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_rejected_edit_comes_back_typed_and_never_shows_the_stored_token() {
    let gq = Instance::new().await;
    let mirror = seed_on_a_host_since_disallowed(&gq).await;
    let uid = gq.resolved().await.uid;
    let (_, etag) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
    let alice = gq.login("alice").await;

    let page = gq
        .save(
            &alice,
            &[
                ("conf_action", "edit_publish_mirror"),
                ("reauth", PASSWORD),
                ("publish_mirror_id", &mirror.id),
                ("publish_mirror_etag", &etag),
                ("label", "half-typed"),
                ("remote_url", "https://example.invalid/acme/public.git"),
                ("publish_branches", "main"),
                ("publish_publisher_name", "Only A Name"),
            ],
        )
        .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let html = &page.body;
    assert!(html.contains("flash-err"), "{html}");
    assert!(html.contains(r#"value="half-typed""#), "{html}");
    assert!(html.contains(r#"value="Only A Name""#), "{html}");
    assert!(
        html.contains(&format!(r#"name="publish_mirror_etag" value="{etag}""#)),
        "{html}"
    );
    assert!(!html.contains(TOKEN), "{html}");
    let (stored, _) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
    assert_ne!(stored.label, "half-typed");
}

#[tokio::test]
async fn a_truncated_preview_says_so_and_is_not_a_pass() {
    use gitquarry_mirror_external::publish::preview::{MAX_PREVIEW_COMMITS, MAX_PREVIEW_PATHS};
    use std::io::Write;
    let gq = Instance::new().await;
    let mirror = publish::create(
        &gq.ctx,
        &gq.resolved().await.uid,
        PublishMirror {
            remote_url: "https://github.com/acme/public.git".to_string(),
            token: MirrorToken::new(TOKEN.to_string()),
            publish_branches: ["main".to_string()].into(),
            unmapped: publish::UnmappedPolicy::Passthrough,
            publisher: Some(Publisher {
                name: "Acme".to_string(),
                email: "publish@acme.example".to_string(),
            }),
            filter: FilterConfig {
                mode: FilterMode::Exclude,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let work = Work::new().await;
    let mut stream = String::new();
    for i in 0..=MAX_PREVIEW_COMMITS {
        let message = format!("c{i}\n");
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter T <t@example.com> {} +0000\ndata {}\n{message}",
            1_700_000_000 + i,
            message.len()
        ));
        let mut files = vec![("file.txt".to_string(), format!("{i}\n"))];
        if i == 0 {
            files.push(("LICENSE".to_string(), "SPDX-License-Identifier: MIT\n".to_string()));
            files.extend((0..MAX_PREVIEW_PATHS).map(|n| (format!("d/f{n:05}.txt"), "x\n".to_string())));
        }
        for (path, body) in files {
            stream.push_str(&format!("M 100644 inline {path}\ndata {}\n{body}\n", body.len()));
        }
    }
    let mut import = std::process::Command::new("git")
        .current_dir(work.path())
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    import.stdin.take().unwrap().write_all(stream.as_bytes()).unwrap();
    assert!(import.wait().unwrap().success());
    work.push(&gq.resolved().await, "refs/heads/main").await;

    // Truncation is the only fault once the preview can list the remote, so
    // the stored record is pointed at an empty local repo, which the form
    // doesn't take.
    let public = tempfile::tempdir().unwrap();
    git(public.path(), &["init", "--quiet", "--bare"]).await;
    let collection = s3db::Collection::new_owned(format!(
        "{}/{}/publish-mirrors",
        gitquarry_core::storage::REPOS_PREFIX,
        gq.resolved().await.uid
    ))
    .without_history();
    let (_, etag) = collection
        .get::<PublishMirror>(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &mirror.id)
        .await
        .unwrap();
    let local = PublishMirror {
        remote_url: public.path().to_string_lossy().to_string(),
        ..mirror.clone()
    };
    let _ = collection
        .put(
            gq.ctx.backend().as_ref(),
            &gq.ctx.cipher,
            &local.id,
            &local,
            etag.as_deref(),
        )
        .await
        .unwrap();

    let root = gq.login("root").await;
    let page = gq
        .save(
            &root,
            &[
                ("conf_action", "preview_publish_mirror"),
                ("publish_mirror_id", &mirror.id),
            ],
        )
        .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let html = &page.body;
    assert!(html.contains("history truncated"), "{html}");
    assert!(html.contains("inconclusive"), "{html}");
    assert!(!html.contains("every gate passes"), "{html}");
    assert!(html.contains("list truncated"), "{html}");
}

/// A history mirror that has published once, into a local bare repo
/// standing in for the forge (pointed at in memory only, as the mirror
/// crate's own run tests do).
async fn published_history_mirror(gq: &Instance, public: &std::path::Path) -> PublishMirror {
    set_extra_hosts(&gq.ctx, &["example.invalid"]).await;
    let resolved = gq.resolved().await;
    let mirror = publish::create(
        &gq.ctx,
        &resolved.uid,
        PublishMirror {
            label: "public".to_string(),
            remote_url: "https://example.invalid/acme/public.git".to_string(),
            token: MirrorToken::new(TOKEN.to_string()),
            mode: publish::PublishMode::History,
            filter: FilterConfig {
                mode: FilterMode::Exclude,
                exclude: vec!["deploy/**".to_string()],
                ..Default::default()
            },
            publish_branches: ["main".to_string()].into(),
            unmapped: publish::UnmappedPolicy::Passthrough,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let work = Work::new().await;
    work.commit(
        &[
            ("LICENSE", "SPDX-License-Identifier: MIT\n"),
            ("src/main.rs", "fn main() {}\n"),
            ("docs/plan.md", "internal\n"),
        ],
        "start\n",
    )
    .await;
    work.push(&resolved, "refs/heads/main").await;
    std::fs::create_dir_all(public).unwrap();
    git(public, &["init", "--quiet", "--bare"]).await;
    let local = PublishMirror {
        remote_url: public.to_string_lossy().to_string(),
        ..mirror.clone()
    };
    // The record names the local repo only while the run lasts: the form posts
    // the URL of a forge.
    store_publish_mirror(&gq.ctx, &resolved.uid, &mirror.id, &local).await;
    publish::run::publish_mirror_now(&gq.ctx, &resolved, &local)
        .await
        .unwrap();
    store_publish_mirror(&gq.ctx, &resolved.uid, &mirror.id, &mirror).await;
    mirror
}

fn history_edit<'a>(mirror: &'a PublishMirror, etag: &'a str, exclude: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("conf_action", "edit_publish_mirror"),
        ("reauth", PASSWORD),
        ("publish_mirror_id", &mirror.id),
        ("publish_mirror_etag", etag),
        ("label", "public"),
        ("remote_url", "https://example.invalid/acme/public.git"),
        ("publish_run_mode", "history"),
        ("publish_mode", "exclude"),
        ("publish_exclude", exclude),
        ("publish_branches", "main"),
        ("publish_unmapped", "passthrough"),
    ]
}

#[tokio::test]
async fn changing_a_published_history_needs_the_confirmed_epoch_bump() {
    let gq = Instance::new().await;
    let public_dir = tempfile::tempdir().unwrap();
    let mirror = published_history_mirror(&gq, &public_dir.path().join("public.git")).await;
    let uid = gq.resolved().await.uid;
    let (_, etag) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
    let alice = gq.login("alice").await;

    let root = gq.login("root").await;
    let page = gq.get(&settings_url("settings_publish"), Some(&root)).await;
    assert!(page.body.contains("history, epoch 0"), "{}", page.body);
    assert!(
        page.body.contains(r#"name="publish_confirm_epoch_bump""#),
        "{}",
        page.body
    );

    let refused = gq
        .save(&alice, &history_edit(&mirror, &etag, "deploy/**\ndocs/**"))
        .await;
    assert_eq!(refused.status, StatusCode::OK, "{}", refused.body);
    assert!(refused.body.contains("flash-err"), "{}", refused.body);
    assert!(refused.body.contains("no longer matches"), "{}", refused.body);
    let (stored, etag) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
    assert_eq!((stored.filter.exclude.len(), stored.filter_epoch), (1, 0));

    let mut confirmed = history_edit(&mirror, &etag, "deploy/**\ndocs/**");
    confirmed.push(("publish_confirm_epoch_bump", "1"));
    let saved = gq.save(&alice, &confirmed).await;
    assert!(saved.body.contains("saved at epoch 1"), "{}", saved.body);
    let (stored, _) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
    assert_eq!((stored.filter.exclude.len(), stored.filter_epoch), (2, 1));

    let preview = gq
        .save(
            &alice,
            &[
                ("conf_action", "preview_publish_mirror"),
                ("publish_mirror_id", &mirror.id),
            ],
        )
        .await;
    assert!(preview.body.contains("epoch 1"), "{}", preview.body);
    assert!(preview.body.contains("FORCE PUSH"), "{}", preview.body);
    assert!(preview.body.contains("commits to rewrite"), "{}", preview.body);
}

#[tokio::test]
async fn a_maintainer_cannot_bump_the_epoch() {
    let gq = Instance::new().await;
    let public_dir = tempfile::tempdir().unwrap();
    let mirror = published_history_mirror(&gq, &public_dir.path().join("public.git")).await;
    gq.user_with_perm("maint", Permission::Maintainer).await;
    let uid = gq.resolved().await.uid;
    let (_, etag) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
    let mut confirmed = history_edit(&mirror, &etag, "deploy/**\ndocs/**");
    confirmed.push(("publish_confirm_epoch_bump", "1"));

    let maint = gq.login("maint").await;
    assert_eq!(gq.save(&maint, &confirmed).await.status, StatusCode::FORBIDDEN);
    let alice = gq.login("alice").await;
    let forged = Session {
        cookie: alice.cookie.clone(),
        csrf: String::new(),
    };
    assert_eq!(gq.save(&forged, &confirmed).await.status, StatusCode::BAD_REQUEST);
    let (stored, _) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
    assert_eq!(stored.filter_epoch, 0);
}

/// #289: the stored token never follows the URL to another host; the form
/// says so next to the token field, and the save is refused until a new one
/// is typed.
#[tokio::test]
async fn a_move_to_another_host_with_a_blank_token_is_refused() {
    let gq = Instance::new().await;
    let mirror = seed_on_a_host_since_disallowed(&gq).await;
    set_extra_hosts(&gq.ctx, &["example.invalid"]).await;
    let uid = gq.resolved().await.uid;
    let alice = gq.login("alice").await;
    let form = gq
        .get(&settings_url("settings_publish"), Some(&gq.login("root").await))
        .await;
    assert!(
        form.body
            .contains("host, scheme or port requires typing the token again"),
        "{}",
        form.body
    );

    for (token, refused) in [("", true), ("s3cr3t-new-token", false)] {
        let (_, etag) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
        let page = gq
            .save(
                &alice,
                &[
                    ("conf_action", "edit_publish_mirror"),
                    ("reauth", PASSWORD),
                    ("publish_mirror_id", &mirror.id),
                    ("publish_mirror_etag", &etag),
                    ("label", "public"),
                    ("remote_url", "https://github.com/acme/public.git"),
                    ("token", token),
                    ("publish_run_mode", "snapshot"),
                    ("publish_publisher_name", "Acme"),
                    ("publish_publisher_email", "publish@acme.example"),
                    ("publish_branches", "main"),
                ],
            )
            .await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(!page.body.contains(TOKEN), "{}", page.body);
        assert_eq!(
            page.body.contains("the host changed: type the token again"),
            refused,
            "{}",
            page.body
        );
        let (stored, _) = publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().unwrap();
        if refused {
            assert_eq!(stored.remote_url, "https://example.invalid/acme/public.git");
            assert_eq!(stored.token.expose(), TOKEN);
        } else {
            assert_eq!(stored.remote_url, "https://github.com/acme/public.git");
            assert_eq!(stored.token.expose(), "s3cr3t-new-token");
        }
    }
}

#[tokio::test]
async fn a_publish_mirror_with_no_label_is_listed_by_its_remote() {
    let gq = Instance::new().await;
    let uid = gq.resolved().await.uid;
    let mirror = PublishMirror {
        remote_url: "https://github.com/acme/public.git".to_string(),
        publish_branches: ["main".to_string()].into(),
        ..Default::default()
    };
    publish::create(&gq.ctx, &uid, mirror).await.unwrap();
    let root = gq.login("root").await;
    let page = gq.get(&settings_url("settings_publish"), Some(&root)).await;
    assert!(page.body.contains("<td>github.com/acme/public"), "{}", page.body);
    assert!(page.body.contains(r#"name="label" value="""#), "{}", page.body);
}

/// The record is gone by then, so the row the page had for the mirror is too.
#[tokio::test]
async fn a_run_log_the_bucket_kept_is_listed_and_can_be_deleted_again() {
    let gq = Instance::new().await;
    let mirror = seed(&gq).await;
    let uid = gq.resolved().await.uid;
    let prefix = format!("repos/{uid}/publish-log/");
    let _ = s3db::Collection::new_owned(format!("repos/{uid}/publish-log"))
        .put(
            gq.ctx.backend().as_ref(),
            &gq.ctx.cipher,
            &mirror.id,
            &PublishLog::default(),
            None,
        )
        .await
        .unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let refusing = AppContext {
        backend: Undeletable::over(Arc::clone(&gq.ctx.backend), &prefix),
        ..gitquarry_test_support::ctx(scratch.path())
    };
    let err = publish::delete(&refusing, &uid, &mirror.id).await.unwrap_err();
    assert!(err.to_string().contains("run log is still in the bucket"), "{err:#}");

    let alice = gq.login("alice").await;
    let html = gq
        .save(&alice, &[("conf_action", "add_publish_mirror"), ("reauth", PASSWORD)])
        .await
        .body;
    assert!(
        html.contains(&format!("run log of the deleted mirror {}", mirror.id)),
        "{html}"
    );

    let fields = [
        ("conf_action", "delete_publish_mirror"),
        ("publish_mirror_id", mirror.id.as_str()),
    ];
    let deleted = gq.save(&alice, &fields).await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.body);
    assert!(
        !deleted.body.contains("run log of the deleted mirror"),
        "{}",
        deleted.body
    );
    assert_eq!(gq.save(&alice, &fields).await.status, StatusCode::NOT_FOUND);
}

/// What s3db archived of a deleted mirror holds both its tokens.
#[tokio::test]
async fn archived_copies_the_bucket_kept_are_listed_and_can_be_purged_again() {
    let gq = Instance::new().await;
    let mirror = seed(&gq).await;
    let uid = gq.resolved().await.uid;
    let archive = format!("repos/{uid}/publish-mirrors/.history/");
    let scratch = tempfile::tempdir().unwrap();
    let refusing = AppContext {
        backend: Undeletable::over(Arc::clone(&gq.ctx.backend), &archive),
        ..gitquarry_test_support::ctx(scratch.path())
    };
    publish::delete(&refusing, &uid, &mirror.id).await.unwrap_err();

    let alice = gq.login("alice").await;
    let html = gq
        .save(&alice, &[("conf_action", "add_publish_mirror"), ("reauth", PASSWORD)])
        .await
        .body;
    let notice = format!("copies of the deleted mirror {}", mirror.id);
    assert!(html.contains(&notice), "{html}");

    let fields = [
        ("conf_action", "delete_publish_mirror"),
        ("publish_mirror_id", mirror.id.as_str()),
    ];
    let deleted = gq.save(&alice, &fields).await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.body);
    assert!(!deleted.body.contains(&notice), "{}", deleted.body);
    let left = gq.ctx.backend().list_prefix(&archive).await.unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(gq.save(&alice, &fields).await.status, StatusCode::NOT_FOUND);
}

/// Without a `.field` wrapper a label and its control flow inline and run
/// into their neighbours.
#[tokio::test]
async fn every_form_control_sits_in_its_own_stacked_field() {
    let gq = Instance::new().await;
    seed(&gq).await;
    let root = gq.login("root").await;
    let page = gq.get(&settings_url("settings_publish"), Some(&root)).await;

    let forms: Vec<&str> = page
        .body
        .split("<form")
        .filter_map(|chunk| chunk.split("</form>").next())
        .filter(|form| {
            form.contains(r#"value="add_publish_mirror""#) || form.contains(r#"value="edit_publish_mirror""#)
        })
        .collect();
    assert_eq!(forms.len(), 2, "{}", page.body);
    for form in forms {
        let mut parts = form.split(r#"<div class="field">"#);
        let mut outside = parts.next().unwrap().to_string();
        for part in parts {
            let (field, rest) = part.split_once("</div>").unwrap();
            assert_eq!(field.matches("<label").count(), 1, "one label per field: {field}");
            outside.push_str(rest);
        }
        let outside = outside.replace(r#"<input type="hidden""#, "");
        for tag in ["<label", "<input", "<select", "<textarea"] {
            assert!(!outside.contains(tag), "{tag} outside a field: {outside}");
        }
    }
}

#[tokio::test]
async fn a_snapshot_preview_says_a_tag_is_not_published() {
    let gq = Instance::new().await;
    let uid = gq.resolved().await.uid;
    let mirror = publish::create(
        &gq.ctx,
        &uid,
        PublishMirror {
            remote_url: "https://github.com/acme/public.git".to_string(),
            publish_branches: ["main".to_string()].into(),
            publish_tags: ["v1".to_string()].into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let work = Work::new().await;
    work.commit(&[("LICENSE", "SPDX-License-Identifier: MIT\n")], "start\n")
        .await;
    git(work.path(), &["tag", "v1"]).await;
    work.push(&gq.resolved().await, "refs/heads/main").await;
    let root = gq.login("root").await;

    let fields = [
        ("conf_action", "preview_publish_mirror"),
        ("publish_mirror_id", mirror.id.as_str()),
    ];
    let html = gq.save(&root, &fields).await.body;

    assert!(html.contains("refs/tags/v1"), "{html}");
    assert!(html.contains("a snapshot publishes no tags"), "{html}");
}

#[tokio::test]
async fn each_publish_mirror_form_ties_its_labels_to_its_own_controls() {
    let gq = Instance::new().await;
    let mirror = seed(&gq).await;
    let root = gq.login("root").await;

    let html = gq.get(&settings_url("settings_publish"), Some(&root)).await.body;

    for form in ["new", mirror.id.as_str()] {
        for name in [
            "label",
            "remote_url",
            "token",
            "publish_run_mode",
            "publish_publisher_name",
            "publish_publisher_email",
            "publish_mode",
            "publish_include",
            "publish_exclude",
            "publish_branches",
            "publish_tags",
            "publish_identities",
            "publish_unmapped",
            "publish_spdx",
            "publish_secret_allowlist",
        ] {
            let id = format!("publish-mirror-{form}-{name}");
            assert!(
                html.contains(&format!(r#"<label for="{id}">"#)),
                "no label for {id}: {html}"
            );
            assert_eq!(
                html.matches(&format!(r#"id="{id}""#)).count(),
                1,
                "one control is {id}: {html}"
            );
        }
    }
}

#[tokio::test]
async fn a_deletion_is_audited_when_the_archived_tokens_stay_in_the_bucket() {
    let mut gq = Instance::new().await;
    let mirror = seed(&gq).await;
    let uid = gq.resolved().await.uid;
    gq.refuse_deletes(&format!("repos/{uid}/publish-mirrors/.history/"));
    let alice = gq.login("alice").await;

    let fields = [
        ("conf_action", "delete_publish_mirror"),
        ("publish_mirror_id", mirror.id.as_str()),
    ];
    let page = gq.save(&alice, &fields).await;

    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
    assert!(publish::get(&gq.ctx, &uid, &mirror.id).await.unwrap().is_none());
    let audited = gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap();
    let deleted = |e: &&gitquarry_core::storage::audit::AuditEntry| {
        e.action == "publish_mirror.delete" && e.actor == "alice" && e.detail.as_deref() == Some(&mirror.id)
    };
    assert_eq!(audited.iter().filter(deleted).count(), 1, "{audited:?}");
}

#[tokio::test]
async fn an_archived_repo_offers_no_publish_and_refuses_one() {
    let gq = Instance::new().await;
    let mirror = seed_on_a_host_since_disallowed(&gq).await;
    let resolved = gq.resolved().await;
    gitquarry_test_support::set_archived(&gq.ctx, &resolved, true).await;
    let root = gq.login("root").await;

    let page = gq.get(&settings_url("settings_publish"), Some(&root)).await;
    assert!(!page.body.contains(r#"value="publish_mirror_now""#), "{}", page.body);
    assert!(page.body.contains(r#"value="preview_publish_mirror""#), "{}", page.body);
    let publish_now = [
        ("conf_action", "publish_mirror_now"),
        ("reauth", PASSWORD),
        ("publish_mirror_id", &mirror.id),
    ];
    let refused = gq.save(&root, &publish_now).await;

    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert!(refused.body.contains("unarchive it first"), "{}", refused.body);
    let log = publish::log::get(&gq.ctx, &resolved.uid, &mirror.id).await.unwrap();
    assert!(log.runs.is_empty());
}
