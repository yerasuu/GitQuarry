//! The tag, deletion, conflict and priority fields of the external-mirror
//! form: off by default, kept across edits, and never a path for the token
//! to come back.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_mirror_external::access::{
    ConflictPolicy, ExternalMirror, OnDiverge, RefDeletionMode, SyncDirection, SyncPriority,
};
use gitquarry_test_support::PASSWORD;
use std::collections::BTreeSet;

const SENTINEL: &str = "ghp_SENTINEL_TOKEN_12345";

async fn mirrors_page(gq: &Instance) -> String {
    let root = gq.login("root").await;
    let page = gq.get(&settings_url("settings_mirrors"), Some(&root)).await;
    assert_eq!(page.status, StatusCode::OK);
    page.body
}

async fn only_mirror(gq: &Instance) -> (ExternalMirror, String) {
    let uid = gq.resolved().await.uid;
    let mut mirrors = gitquarry_mirror_external::domain::list_with_etags(&gq.ctx, &uid)
        .await
        .unwrap();
    assert_eq!(mirrors.len(), 1, "{mirrors:?}");
    mirrors.remove(0)
}

const ADD: &[(&str, &str)] = &[
    ("conf_action", "add_mirror"),
    ("reauth", PASSWORD),
    ("remote_url", "https://github.com/acme/demo.git"),
    ("token", SENTINEL),
    ("label", "backup"),
    ("direction", "bidirectional"),
    ("mirror_enabled", "1"),
    ("tag_patterns", "v*, release/**"),
    ("deletions", "confirm"),
    ("move_tags", "1"),
    ("max_deletions_per_run", "3"),
    ("sync_priority", "80"),
    ("on_diverge_branches", "local_wins"),
    ("on_diverge_tags", "remote_wins"),
    ("on_diverge_releases", "newest_wins"),
    ("on_diverge_assets", "manual"),
];

#[tokio::test]
async fn the_add_form_starts_with_everything_off() {
    let gq = Instance::new().await;
    let html = mirrors_page(&gq).await;
    assert!(html.contains(r#"name="tag_patterns" value="""#), "{html}");
    assert!(html.contains(r#"name="move_tags" value="1">"#), "{html}");
    assert!(html.contains(r#"option value="off" selected"#), "{html}");
    assert!(html.contains(r#"name="max_deletions_per_run""#), "{html}");
    assert!(
        !html.contains(r#"name="max_deletions_per_run" min="1" max="1000" value="#),
        "{html}"
    );
    assert!(
        html.contains(r#"name="sync_priority" min="0" max="100" value="50""#),
        "{html}"
    );
    for class in ["branches", "tags", "releases", "assets"] {
        assert!(html.contains(&format!(r#"select name="on_diverge_{class}""#)), "{html}");
    }
    assert_eq!(html.matches(r#"option value="manual" selected"#).count(), 4, "{html}");
    assert!(html.contains("Off by default"), "{html}");
    assert!(html.contains("capped per run"), "{html}");
    assert!(html.contains("recoverable record"), "{html}");
    assert!(
        html.contains(r#"<p class="hint">Warning: with an automatic level"#),
        "{html}"
    );
    assert_eq!(html.matches("no effect yet").count(), 1, "{html}");
    assert!(html.contains("an asset conflict stays manual"), "{html}");
    assert!(html.contains("For releases, the level decides"), "{html}");
}

#[tokio::test]
async fn an_add_stores_every_field_and_the_edit_form_shows_them_without_the_token() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let added = gq.save(&root, ADD).await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.body);
    assert!(added.body.contains("token saved."), "{}", added.body);

    let (mirror, _) = only_mirror(&gq).await;
    assert_eq!(
        mirror.tag_patterns,
        BTreeSet::from(["v*".to_string(), "release/**".to_string()])
    );
    assert_eq!(mirror.deletions, RefDeletionMode::Confirm);
    assert!(mirror.move_tags);
    assert_eq!(mirror.max_deletions_per_run, Some(3));
    assert_eq!(mirror.sync_priority, SyncPriority(80));
    assert_eq!(
        mirror.on_diverge,
        ConflictPolicy {
            branches: OnDiverge::LocalWins,
            tags: OnDiverge::RemoteWins,
            releases: OnDiverge::NewestWins,
            assets: OnDiverge::Manual,
        }
    );

    let html = mirrors_page(&gq).await;
    assert!(html.contains(r#"name="tag_patterns" value="release/**, v*""#), "{html}");
    assert!(html.contains(r#"name="move_tags" value="1" checked"#), "{html}");
    assert!(html.contains(r#"option value="confirm" selected"#), "{html}");
    assert!(html.contains(r#"max="1000" value="3""#), "{html}");
    assert!(html.contains(r#"max="100" value="80""#), "{html}");
    assert!(html.contains(r#"option value="local_wins" selected"#), "{html}");
    assert!(html.contains(r#"option value="remote_wins" selected"#), "{html}");
    assert!(html.contains(r#"option value="newest_wins" selected"#), "{html}");
    assert!(
        html.contains(r#"<p class="flash flash-warn" role="alert">Warning: with an automatic level"#),
        "{html}"
    );
    for body in [&added.body, &html] {
        assert!(!body.contains(SENTINEL), "{body}");
    }
}

#[tokio::test]
async fn a_level_for_releases_alone_warns_that_the_sync_may_overwrite() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let form: Vec<(&str, &str)> = ADD
        .iter()
        .map(|&(field, value)| match field {
            "on_diverge_branches" | "on_diverge_tags" => (field, "manual"),
            "on_diverge_releases" => (field, "local_wins"),
            _ => (field, value),
        })
        .collect();
    let added = gq.save(&root, &form).await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.body);

    let (mirror, _) = only_mirror(&gq).await;
    assert_eq!(
        mirror.on_diverge,
        ConflictPolicy {
            releases: OnDiverge::LocalWins,
            ..Default::default()
        }
    );
    let html = mirrors_page(&gq).await;
    assert!(
        html.contains(r#"<p class="flash flash-warn" role="alert">Warning: with an automatic level"#),
        "{html}"
    );
}

#[tokio::test]
async fn an_edit_with_a_blank_token_changes_the_fields_and_keeps_the_token() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    gq.save(&root, ADD).await;
    let (mirror, etag) = only_mirror(&gq).await;

    let edited = gq
        .save(
            &root,
            &[
                ("conf_action", "edit_mirror"),
                ("reauth", PASSWORD),
                ("mirror_id", &mirror.id),
                ("mirror_etag", &etag),
                ("remote_url", "https://github.com/acme/demo.git"),
                ("token", ""),
                ("label", "backup"),
                ("direction", "push_only"),
                ("tag_patterns", "v2*"),
                ("deletions", "auto"),
                ("max_deletions_per_run", ""),
                ("sync_priority", ""),
                ("on_diverge_tags", "local_wins"),
            ],
        )
        .await;
    assert_eq!(edited.status, StatusCode::OK, "{}", edited.body);
    assert!(!edited.body.contains("flash-err"), "{}", edited.body);
    assert!(!edited.body.contains(SENTINEL), "{}", edited.body);

    let (stored, _) = only_mirror(&gq).await;
    assert_eq!(stored.token.expose(), SENTINEL);
    assert_eq!(stored.tag_patterns, BTreeSet::from(["v2*".to_string()]));
    assert_eq!(stored.deletions, RefDeletionMode::Auto);
    assert!(!stored.move_tags);
    assert_eq!(stored.max_deletions_per_run, None);
    assert_eq!(stored.sync_priority, SyncPriority::default());
    assert_eq!(
        stored.on_diverge,
        ConflictPolicy {
            tags: OnDiverge::LocalWins,
            ..Default::default()
        }
    );
}

/// The direction can't write the side a level would overwrite, or a number
/// field isn't a number: the save is refused with a flash, the stored
/// mirror is unchanged and the token isn't echoed.
#[tokio::test]
async fn an_edit_the_mirror_cant_honour_is_refused_and_changes_nothing() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    gq.save(&root, ADD).await;
    let (mirror, etag) = only_mirror(&gq).await;

    for (field, value, expected) in [
        ("direction", "push_only", "needs a direction that pulls"),
        (
            "max_deletions_per_run",
            "lots",
            "max deletions per run must be a number",
        ),
        ("max_deletions_per_run", "0", "set deletions to off"),
        ("sync_priority", "101", "sync priority must be between 0 and 100"),
        ("sync_priority", "high", "priority must be a number"),
        ("tag_patterns", "refs/tags/v*", "tag pattern"),
    ] {
        let mut fields: Vec<(&str, &str)> = ADD
            .iter()
            .copied()
            .filter(|(name, _)| !["conf_action", "reauth", "token"].contains(name) && *name != field)
            .collect();
        fields.extend([
            ("conf_action", "edit_mirror"),
            ("reauth", PASSWORD),
            ("mirror_id", mirror.id.as_str()),
            ("mirror_etag", etag.as_str()),
            ("token", ""),
            (field, value),
        ]);
        let saved = gq.save(&root, &fields).await;
        assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
        assert!(saved.body.contains("flash-err"), "{field}={value}: {}", saved.body);
        assert!(saved.body.contains(expected), "{field}={value}: {}", saved.body);
        assert!(!saved.body.contains(SENTINEL), "{}", saved.body);
    }

    let (stored, stored_etag) = only_mirror(&gq).await;
    assert_eq!(stored_etag, etag);
    assert_eq!(stored.direction, SyncDirection::Bidirectional);
    assert_eq!(stored.max_deletions_per_run, Some(3));
}

#[tokio::test]
async fn an_add_the_mirror_cant_honour_stores_nothing() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let mut fields = ADD.to_vec();
    fields.retain(|(name, _)| *name != "direction");
    fields.push(("direction", "pull_only"));
    let saved = gq.save(&root, &fields).await;
    assert!(saved.body.contains("needs a direction that pushes"), "{}", saved.body);
    assert!(!saved.body.contains(SENTINEL), "{}", saved.body);
    let uid = gq.resolved().await.uid;
    assert!(
        gitquarry_mirror_external::domain::list(&gq.ctx, &uid)
            .await
            .unwrap()
            .is_empty()
    );
}
