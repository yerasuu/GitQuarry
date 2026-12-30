//! `PublishMirror` storage and the save edge: everything a form submits is
//! validated before it is stored, and the host allowlist applies exactly as
//! it does to an external mirror.

use gitquarry_core::app::AppContext;
use gitquarry_core::storage::Cas;
use gitquarry_mirror_external::publish::{
    self, FilterConfig, IdentityMapping, MirrorToken, PublishMirror, SecretAllow,
};
use gitquarry_test_support::ctx;

fn sample() -> PublishMirror {
    PublishMirror {
        label: "public".to_string(),
        remote_url: "https://github.com/acme/public.git".to_string(),
        filter: FilterConfig {
            include: vec!["src/**".to_string(), "LICENSE".to_string()],
            exclude: vec!["*.env".to_string()],
            ..Default::default()
        },
        publish_branches: ["main".to_string()].into(),
        publish_tags: ["v*".to_string()].into(),
        ..Default::default()
    }
}

async fn repo(ctx: &AppContext) -> gitquarry_core::storage::uid::Uid {
    gitquarry_test_support::repo(ctx, "alice/private").await.uid
}

#[tokio::test]
async fn create_get_update_list_delete_round_trip() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = repo(&ctx).await;

    let created = publish::create(
        &ctx,
        &uid,
        PublishMirror {
            id: "ignored".to_string(),
            ..sample()
        },
    )
    .await
    .unwrap();
    assert_ne!(created.id, "ignored", "create mints its own id");

    let (mut stored, etag) = publish::get(&ctx, &uid, &created.id).await.unwrap().unwrap();
    assert_eq!(stored.filter.include, ["src/**", "LICENSE"]);
    assert!(stored.filter.exclude_submodules && stored.filter.strip_empty_dirs);

    stored.label = "renamed".to_string();
    assert!(matches!(
        publish::update(&ctx, &uid, &stored, &etag).await.unwrap(),
        Cas::Ok
    ));
    assert!(
        matches!(
            publish::update(&ctx, &uid, &stored, &etag).await.unwrap(),
            Cas::Conflict
        ),
        "a stale etag loses the race"
    );

    let listed = publish::list_with_etags(&ctx, &uid).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0.label, "renamed");

    publish::delete(&ctx, &uid, &created.id).await.unwrap();
    assert!(publish::get(&ctx, &uid, &created.id).await.unwrap().is_none());
}

#[tokio::test]
async fn a_host_outside_the_allowlist_is_refused_at_save() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = repo(&ctx).await;
    let err = publish::create(
        &ctx,
        &uid,
        PublishMirror {
            remote_url: "https://evil.example/acme/public.git".to_string(),
            ..sample()
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("evil.example"), "{err}");
    assert!(publish::list_with_etags(&ctx, &uid).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_ref_pattern_aimed_outside_heads_and_tags_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = repo(&ctx).await;
    for pattern in [
        "refs/merge-requests/*",
        "refs/notes/commits",
        "refs/gitquarry/x",
        "-x",
        "a..b",
    ] {
        let mirror = PublishMirror {
            publish_branches: [pattern.to_string()].into(),
            ..sample()
        };
        assert!(
            publish::create(&ctx, &uid, mirror).await.is_err(),
            "{pattern} accepted as a branch pattern"
        );
    }
}

#[tokio::test]
async fn untrusted_fields_are_validated_before_storing() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = repo(&ctx).await;
    let bad = [
        PublishMirror {
            filter: FilterConfig {
                exclude: vec!["!deploy/**".to_string()],
                ..Default::default()
            },
            ..sample()
        },
        PublishMirror {
            filter: FilterConfig {
                include: vec!["../outside".to_string()],
                ..Default::default()
            },
            ..sample()
        },
        PublishMirror {
            identities: vec![IdentityMapping {
                private: "ana@internal.corp".to_string(),
                public: "ana>\ncommitter x".to_string(),
                name: None,
            }],
            ..sample()
        },
        PublishMirror {
            spdx: Some("MIT\nEvil".to_string()),
            ..sample()
        },
        PublishMirror {
            secret_allowlist: [SecretAllow {
                path: "a".to_string(),
                sha: "not-a-sha".to_string(),
            }]
            .into(),
            ..sample()
        },
        PublishMirror {
            remote_url: "https://user:pw@github.com/acme/public.git".to_string(),
            ..sample()
        },
        PublishMirror {
            inbound_token: MirrorToken::new("read:only@evil".to_string()),
            ..sample()
        },
    ];
    for mirror in bad {
        assert!(
            publish::create(&ctx, &uid, mirror.clone()).await.is_err(),
            "{mirror:?} accepted"
        );
    }
}

#[tokio::test]
async fn an_enabled_mirror_needs_a_token_and_lands_in_the_sweep_index() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = repo(&ctx).await;
    let enabled = PublishMirror {
        enabled: true,
        ..sample()
    };
    assert!(publish::create(&ctx, &uid, enabled.clone()).await.is_err(), "no token");
    let stored = publish::create(
        &ctx,
        &uid,
        PublishMirror {
            token: publish::MirrorToken::new("tok3n".to_string()),
            ..enabled
        },
    )
    .await
    .unwrap();
    let indexed = gitquarry_core::storage::settings::list_repos_with_enabled_mirrors(ctx.backend().as_ref())
        .await
        .unwrap();
    assert_eq!(indexed, std::slice::from_ref(&uid));

    publish::delete(&ctx, &uid, &stored.id).await.unwrap();
    let indexed = gitquarry_core::storage::settings::list_repos_with_enabled_mirrors(ctx.backend().as_ref())
        .await
        .unwrap();
    assert!(indexed.is_empty());
}

/// What reaches the remote is covered in `publish_run.rs`; this is which
/// mirrors the sweep runs at all. The allowlist is narrowed after saving,
/// so a mirror the sweep does run stops at the host gate, with no network.
#[tokio::test]
async fn the_sweep_runs_enabled_mirrors_of_live_repos_only_and_rechecks_the_host() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let resolved = gitquarry_test_support::repo(&ctx, "alice/private").await;
    set_extra_hosts(&ctx, &["example.invalid"]).await;
    let on_remote = PublishMirror {
        remote_url: "https://example.invalid/acme/public.git".to_string(),
        token: publish::MirrorToken::new("tok3n".to_string()),
        ..sample()
    };
    let enabled = publish::create(
        &ctx,
        &resolved.uid,
        PublishMirror {
            enabled: true,
            ..on_remote.clone()
        },
    )
    .await
    .unwrap();
    let disabled = publish::create(&ctx, &resolved.uid, on_remote).await.unwrap();
    set_extra_hosts(&ctx, &[]).await;

    publish::run::publish_repo_mirrors(&ctx, &resolved).await.unwrap();

    let ran = publish::log::get(&ctx, &resolved.uid, &enabled.id).await.unwrap();
    assert_eq!(ran.runs.len(), 1);
    assert_eq!(ran.runs[0].outcome, publish::log::RunOutcome::Blocked);
    assert!(
        ran.last_error.as_deref().unwrap().contains("example.invalid"),
        "{ran:?}"
    );
    let skipped = publish::log::get(&ctx, &resolved.uid, &disabled.id).await.unwrap();
    assert!(skipped.runs.is_empty());

    let (mut config, etag) = resolved.remote.get_repo_config().await.unwrap();
    config.deleted_at = Some(1);
    let _ = gitquarry_core::storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    publish::run::publish_repo_mirrors(&ctx, &resolved).await.unwrap();
    let after_delete = publish::log::get(&ctx, &resolved.uid, &enabled.id).await.unwrap();
    assert_eq!(after_delete.runs.len(), 1, "a deleted repo is published nowhere");
}

#[tokio::test]
async fn a_new_url_drops_how_the_last_run_went_at_the_old_one() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let resolved = gitquarry_test_support::repo(&ctx, "alice/private").await;
    set_extra_hosts(&ctx, &["example.invalid"]).await;
    let created = publish::create(
        &ctx,
        &resolved.uid,
        PublishMirror {
            remote_url: "https://example.invalid/acme/public.git".to_string(),
            token: publish::MirrorToken::new("tok3n".to_string()),
            enabled: true,
            ..sample()
        },
    )
    .await
    .unwrap();
    set_extra_hosts(&ctx, &[]).await;
    publish::run::publish_repo_mirrors(&ctx, &resolved).await.unwrap();
    set_extra_hosts(&ctx, &["example.invalid"]).await;

    for (url, error_stays) in [
        (created.remote_url.as_str(), true),
        ("https://example.invalid/acme/other.git", false),
    ] {
        let (mut mirror, etag) = publish::get(&ctx, &resolved.uid, &created.id).await.unwrap().unwrap();
        mirror.remote_url = url.to_string();
        let _ = publish::update(&ctx, &resolved.uid, &mirror, &etag).await.unwrap();
        let log = publish::log::get(&ctx, &resolved.uid, &created.id).await.unwrap();
        assert_eq!(log.last_error.is_some(), error_stays, "{url}");
        assert_eq!(log.runs.len(), 1, "the record of the runs stays");
    }
}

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

/// The push token and the inbound one both go to the remote's host, so
/// neither may follow the URL to another scheme, host or port (#289).
#[tokio::test]
async fn a_move_to_another_endpoint_needs_new_tokens_and_a_path_change_does_not() {
    use gitquarry_mirror_external::domain::HostChangedTokenRequired;
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let uid = repo(&ctx).await;
    let created = publish::create(
        &ctx,
        &uid,
        PublishMirror {
            token: MirrorToken::new("push-OLD".to_string()),
            inbound_token: MirrorToken::new("read-OLD".to_string()),
            ..sample()
        },
    )
    .await
    .unwrap();

    let (stored, etag) = publish::get(&ctx, &uid, &created.id).await.unwrap().unwrap();
    let moves = [
        ("https://gitlab.com/acme/public.git", Some("push-NEW"), None),
        // Plain http to a built-in forge never gets this far: the host gate
        // refuses it first, whatever the tokens.
        ("https://codeberg.org/acme/public.git", None, None),
        ("https://github.com:8443/acme/public.git", Some("push-NEW"), None),
        ("https://gitlab.com/acme/public.git", None, Some("read-NEW")),
    ];
    for (url, push, inbound) in moves {
        let mut edited = stored.clone();
        edited.remote_url = url.to_string();
        if let Some(push) = push {
            edited.token = MirrorToken::new(push.to_string());
        }
        if let Some(inbound) = inbound {
            edited.inbound_token = MirrorToken::new(inbound.to_string());
        }
        let err = publish::update(&ctx, &uid, &edited, &etag).await.unwrap_err();
        assert!(
            err.downcast_ref::<HostChangedTokenRequired>().is_some(),
            "{url}: {err:#}"
        );
    }
    let (unchanged, unchanged_etag) = publish::get(&ctx, &uid, &created.id).await.unwrap().unwrap();
    assert_eq!(unchanged.remote_url, stored.remote_url);
    assert_eq!(unchanged.token.expose(), "push-OLD");
    assert_eq!(unchanged.inbound_token.expose(), "read-OLD");
    assert_eq!(unchanged_etag, etag);

    let mut renamed = stored.clone();
    renamed.remote_url = "https://github.com/acme/renamed.git".to_string();
    assert!(matches!(
        publish::update(&ctx, &uid, &renamed, &etag).await.unwrap(),
        Cas::Ok
    ));
    let (renamed, etag) = publish::get(&ctx, &uid, &created.id).await.unwrap().unwrap();
    assert_eq!(renamed.token.expose(), "push-OLD");

    let mut moved = renamed;
    moved.remote_url = "https://gitlab.com/acme/public.git".to_string();
    moved.token = MirrorToken::new("push-NEW".to_string());
    moved.inbound_token = MirrorToken::new("read-NEW".to_string());
    assert!(matches!(
        publish::update(&ctx, &uid, &moved, &etag).await.unwrap(),
        Cas::Ok
    ));
}
