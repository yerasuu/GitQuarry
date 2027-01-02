use gitquarry_core::app::ResolvedRepo;
use gitquarry_core::domain::repo::*;
use gitquarry_core::mirror::RefActor;
use gitquarry_core::storage::remote::{Manifest, Remote};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{self, Cas};
use gitquarry_test_support::Work;
use std::sync::Arc;

async fn test_resolved(root: &std::path::Path) -> ResolvedRepo {
    let uid = Uid::from("team/proj".to_string());
    let backend = gitquarry_test_support::backend(root);
    gitquarry_test_support::repo_config(backend.as_ref(), &gitquarry_test_support::cipher(), &uid, "team/proj").await;
    let remote = Remote::new(backend, "repos/team/proj".to_string(), gitquarry_test_support::cipher());
    ResolvedRepo { uid, remote }
}

async fn two_browsers_on_one_bucket(root: &std::path::Path) -> (ResolvedRepo, ResolvedRepo) {
    let uid = Uid::from("team/proj".to_string());
    let backend = gitquarry_test_support::files_backend(root);
    gitquarry_test_support::repo_config(backend.as_ref(), &gitquarry_test_support::cipher(), &uid, "team/proj").await;
    let mk = || {
        Remote::new(
            gitquarry_test_support::files_backend(root),
            "repos/team/proj".to_string(),
            gitquarry_test_support::cipher(),
        )
    };
    (
        ResolvedRepo {
            uid: Uid::from("team/proj".to_string()),
            remote: mk(),
        },
        ResolvedRepo {
            uid: Uid::from("team/proj".to_string()),
            remote: mk(),
        },
    )
}

/// Two writers with independent LocalBackends over one bucket: the rev
/// counter is in-process state, so the tab whose read predates the other
/// tab's write holds a stale etag — exactly what the web UI's 30 s settings
/// cache serves its handlers (kb #213). The writers then retry past the
/// first conflict: after it, their fresh read sees the other tab's write
/// and their re-put lands, which is the whole point of the loop.
#[tokio::test]
async fn manifest_writers_retry_once_past_a_push_that_raced_their_cached_etag() {
    let dir = tempfile::tempdir().unwrap();
    let work = Work::new().await;
    let tagged = work.commit(&[("f.txt", "1\n")], "tagged").await;
    let (ui, pusher) = two_browsers_on_one_bucket(dir.path()).await;
    let (_empty, etag0) = ui.remote.get_manifest().await.unwrap();
    assert_eq!(
        ui.remote
            .put_manifest(&Manifest::default(), etag0.as_deref())
            .await
            .unwrap(),
        Cas::Ok
    );
    let (mut manifest, manifest_etag) = ui.remote.get_manifest().await.unwrap();
    manifest.refs.insert("refs/heads/main".to_string(), "1".repeat(40));
    assert_eq!(
        ui.remote
            .put_manifest(&manifest, manifest_etag.as_deref())
            .await
            .unwrap(),
        Cas::Ok
    );

    // The UI's writer reads; a push (an independent writer) then lands
    // refs/heads/feature; the UI's stale etag conflicts on its first put.
    let (stale_manifest, stale_etag) = ui.remote.get_manifest().await.unwrap();
    let (mut pushed, _push_etag) = pusher.remote.get_manifest().await.unwrap();
    pushed.refs.insert("refs/heads/feature".to_string(), "2".repeat(40));
    let (_, push_etag) = pusher.remote.get_manifest().await.unwrap();
    assert_eq!(
        pusher.remote.put_manifest(&pushed, push_etag.as_deref()).await.unwrap(),
        Cas::Ok
    );
    assert_eq!(
        ui.remote
            .put_manifest(&stale_manifest, stale_etag.as_deref())
            .await
            .unwrap(),
        Cas::Conflict,
        "precondition: the stale etag really does conflict"
    );

    // After that first conflict the key was evicted, so one retry wins.
    assert_eq!(
        set_default_branch(&ui, "feature", gitquarry_i18n::Locale::Es)
            .await
            .unwrap(),
        Cas::Ok
    );
    let (manifest, _) = ui.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.head.as_deref(), Some("refs/heads/feature"));

    let (stale, stale_etag) = ui.remote.get_manifest().await.unwrap();
    let (mut pushed, _) = pusher.remote.get_manifest().await.unwrap();
    pushed.refs.insert("refs/heads/hotfix".to_string(), "3".repeat(40));
    let (_, push_etag) = pusher.remote.get_manifest().await.unwrap();
    assert_eq!(
        pusher.remote.put_manifest(&pushed, push_etag.as_deref()).await.unwrap(),
        Cas::Ok
    );
    assert_eq!(
        ui.remote.put_manifest(&stale, stale_etag.as_deref()).await.unwrap(),
        Cas::Conflict
    );
    assert_eq!(
        create_tag(
            &ui,
            &work.git_dir(),
            "v1.0",
            &tagged,
            &RefActor::account("alice"),
            gitquarry_i18n::Locale::Es
        )
        .await
        .unwrap(),
        Cas::Ok
    );

    let (stale, stale_etag) = ui.remote.get_manifest().await.unwrap();
    let (mut pushed, _) = pusher.remote.get_manifest().await.unwrap();
    pushed.refs.insert("refs/heads/topic".to_string(), "5".repeat(40));
    let (_, push_etag) = pusher.remote.get_manifest().await.unwrap();
    assert_eq!(
        pusher.remote.put_manifest(&pushed, push_etag.as_deref()).await.unwrap(),
        Cas::Ok
    );
    assert_eq!(
        ui.remote.put_manifest(&stale, stale_etag.as_deref()).await.unwrap(),
        Cas::Conflict
    );
    assert_eq!(
        delete_branch(&ui, "hotfix", gitquarry_i18n::Locale::Es).await.unwrap(),
        Cas::Ok
    );
    let (manifest, _) = ui.remote.get_manifest().await.unwrap();
    assert!(!manifest.refs.contains_key("refs/heads/hotfix"));
}

#[tokio::test]
async fn create_tag_writes_the_ref_into_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let work = Work::new().await;
    let tagged = work.commit(&[("f.txt", "1\n")], "tagged").await;
    let resolved = test_resolved(dir.path()).await;
    assert_eq!(
        create_tag(
            &resolved,
            &work.git_dir(),
            "v1.0",
            &tagged,
            &RefActor::account("alice"),
            gitquarry_i18n::Locale::Es
        )
        .await
        .unwrap(),
        Cas::Ok
    );
    let (manifest, _etag) = resolved.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/tags/v1.0"), Some(&tagged));
}

#[tokio::test]
async fn create_tag_rejects_a_name_that_already_names_a_ref() {
    let dir = tempfile::tempdir().unwrap();
    let work = Work::new().await;
    let tagged = work.commit(&[("f.txt", "1\n")], "tagged").await;
    let resolved = test_resolved(dir.path()).await;
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/tags/v1.0".to_string(), "a".repeat(40));
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();

    assert!(
        create_tag(
            &resolved,
            &work.git_dir(),
            "v1.0",
            &tagged,
            &RefActor::account("alice"),
            gitquarry_i18n::Locale::Es
        )
        .await
        .is_err()
    );
}

/// git can't hold both, so a manifest with the pair stops every mirror of
/// the repo from syncing.
#[tokio::test]
async fn create_tag_rejects_a_name_nested_in_another_tags_or_around_it() {
    let dir = tempfile::tempdir().unwrap();
    let work = Work::new().await;
    let tagged = work.commit(&[("f.txt", "1\n")], "tagged").await;
    let resolved = test_resolved(dir.path()).await;
    let mut manifest = Manifest::default();
    for tag in ["v1", "v2/rc1"] {
        manifest.refs.insert(format!("refs/tags/{tag}"), "a".repeat(40));
    }
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();

    for (tag, other) in [("v1/rc1", "v1"), ("v2", "v2/rc1")] {
        let err = create_tag(
            &resolved,
            &work.git_dir(),
            tag,
            &tagged,
            &RefActor::account("alice"),
            gitquarry_i18n::Locale::En,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(&format!("'{other}'")), "{err}");
    }
    assert_eq!(resolved.remote.get_manifest().await.unwrap().0.refs, manifest.refs);
    for tag in ["v1.1", "v2/rc2"] {
        let _ = create_tag(
            &resolved,
            &work.git_dir(),
            tag,
            &tagged,
            &RefActor::account("alice"),
            gitquarry_i18n::Locale::En,
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn delete_tag_removes_the_ref_from_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let resolved = test_resolved(dir.path()).await;
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/tags/v1.0".to_string(), "a".repeat(40));
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();

    assert_eq!(
        delete_tag(&resolved, "v1.0", gitquarry_i18n::Locale::Es).await.unwrap(),
        Cas::Ok
    );
    let (manifest, _etag) = resolved.remote.get_manifest().await.unwrap();
    assert!(!manifest.refs.contains_key("refs/tags/v1.0"));
}

#[tokio::test]
async fn delete_tag_rejects_a_nonexistent_tag() {
    let dir = tempfile::tempdir().unwrap();
    let resolved = test_resolved(dir.path()).await;
    assert!(delete_tag(&resolved, "v1.0", gitquarry_i18n::Locale::Es).await.is_err());
}

#[tokio::test]
async fn delete_tag_rejects_a_protected_tag_even_though_it_exists() {
    let dir = tempfile::tempdir().unwrap();
    let backend = gitquarry_test_support::backend(dir.path());
    let cipher = gitquarry_test_support::cipher();
    let remote = Remote::new(Arc::clone(&backend), "repos/team/proj".to_string(), Arc::clone(&cipher));
    let resolved = ResolvedRepo {
        uid: Uid::from("team/proj".to_string()),
        remote,
    };

    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/tags/v1.0".to_string(), "a".repeat(40));
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();

    let mut config = gitquarry_core::storage::entities::RepoConfig::default();
    config.protected_tags.insert("v1.0".to_string());
    let _ = storage::settings::put_repo_config(backend.as_ref(), "team/proj", &config, None, &cipher)
        .await
        .unwrap();

    assert!(delete_tag(&resolved, "v1.0", gitquarry_i18n::Locale::Es).await.is_err());
    let (manifest, _etag) = resolved.remote.get_manifest().await.unwrap();
    assert!(manifest.refs.contains_key("refs/tags/v1.0"));
}

/// Decision #278: the release goes first, then the tag.
#[tokio::test]
async fn delete_tag_refuses_a_tag_with_a_release_until_the_release_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let resolved = test_resolved(dir.path()).await;
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/tags/v1.0".to_string(), "a".repeat(40));
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();
    let release = gitquarry_core::storage::remote::ReleaseMeta {
        tag: "v1.0".to_string(),
        title: "v1.0".to_string(),
        ..Default::default()
    };
    let _ = resolved.remote.put_release(&release, None).await.unwrap();

    let err = delete_tag(&resolved, "v1.0", gitquarry_i18n::Locale::En)
        .await
        .unwrap_err();
    let refused = err.downcast_ref::<TagHasRelease>().expect("a typed refusal");
    assert_eq!(refused.tag, "v1.0");
    assert_eq!(err.to_string(), "tag 'v1.0' has a release; delete the release first");
    let (manifest, _etag) = resolved.remote.get_manifest().await.unwrap();
    assert!(manifest.refs.contains_key("refs/tags/v1.0"));

    resolved.remote.delete_release("v1.0").await.unwrap();
    assert_eq!(
        delete_tag(&resolved, "v1.0", gitquarry_i18n::Locale::En).await.unwrap(),
        Cas::Ok
    );
    let (manifest, _etag) = resolved.remote.get_manifest().await.unwrap();
    assert!(!manifest.refs.contains_key("refs/tags/v1.0"));
}

#[tokio::test]
async fn delete_branch_removes_the_ref_from_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let resolved = test_resolved(dir.path()).await;
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/heads/feature".to_string(), "a".repeat(40));
    manifest.head = Some("refs/heads/main".to_string());
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();

    assert_eq!(
        delete_branch(&resolved, "feature", gitquarry_i18n::Locale::Es)
            .await
            .unwrap(),
        Cas::Ok
    );
    let (manifest, _etag) = resolved.remote.get_manifest().await.unwrap();
    assert!(!manifest.refs.contains_key("refs/heads/feature"));
}

#[tokio::test]
async fn delete_branch_rejects_a_nonexistent_branch() {
    let dir = tempfile::tempdir().unwrap();
    let resolved = test_resolved(dir.path()).await;
    assert!(
        delete_branch(&resolved, "feature", gitquarry_i18n::Locale::Es)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn delete_branch_rejects_the_default_branch() {
    let dir = tempfile::tempdir().unwrap();
    let resolved = test_resolved(dir.path()).await;
    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/heads/main".to_string(), "a".repeat(40));
    manifest.head = Some("refs/heads/main".to_string());
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();

    assert!(
        delete_branch(&resolved, "main", gitquarry_i18n::Locale::Es)
            .await
            .is_err()
    );
    let (manifest, _etag) = resolved.remote.get_manifest().await.unwrap();
    assert!(manifest.refs.contains_key("refs/heads/main"));
}

#[tokio::test]
async fn delete_branch_rejects_a_protected_branch_even_though_it_exists() {
    let dir = tempfile::tempdir().unwrap();
    let backend = gitquarry_test_support::backend(dir.path());
    let cipher = gitquarry_test_support::cipher();
    let remote = Remote::new(Arc::clone(&backend), "repos/team/proj".to_string(), Arc::clone(&cipher));
    let resolved = ResolvedRepo {
        uid: Uid::from("team/proj".to_string()),
        remote,
    };

    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/heads/release".to_string(), "a".repeat(40));
    manifest.head = Some("refs/heads/main".to_string());
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();

    let mut config = gitquarry_core::storage::entities::RepoConfig::default();
    config.protected_branches.insert("release".to_string());
    let _ = storage::settings::put_repo_config(backend.as_ref(), "team/proj", &config, None, &cipher)
        .await
        .unwrap();

    assert!(
        delete_branch(&resolved, "release", gitquarry_i18n::Locale::Es)
            .await
            .is_err()
    );
    let (manifest, _etag) = resolved.remote.get_manifest().await.unwrap();
    assert!(manifest.refs.contains_key("refs/heads/release"));
}

#[test]
fn slugify_repo_name_replaces_unsafe_characters_and_preserves_case() {
    assert_eq!(slugify_repo_name("My Cool Repo!").as_deref(), Some("My-Cool-Repo"));
    assert_eq!(slugify_repo_name("  weird///na@me  ").as_deref(), Some("weird-na-me"));
    assert_eq!(
        slugify_repo_name("already-clean_v1.0").as_deref(),
        Some("already-clean_v1.0")
    );
}

#[test]
fn slugify_repo_name_drops_names_with_nothing_safe_to_keep() {
    assert_eq!(slugify_repo_name("   "), None);
    assert_eq!(slugify_repo_name("!!!"), None);
    assert_eq!(slugify_repo_name("日本語"), None);
}

#[test]
fn slugify_repo_name_caps_length_and_retrims() {
    let long = "a".repeat(150);
    let slug = slugify_repo_name(&long).unwrap();
    assert_eq!(slug.len(), 100);

    let long_with_trailing_dash = format!("{}-{}", "a".repeat(99), "b".repeat(50));
    let slug = slugify_repo_name(&long_with_trailing_dash).unwrap();
    assert!(!slug.ends_with('-'));
}

#[test]
fn parse_csv_field_splits_and_trims() {
    let branches = parse_csv_field("main, release/1.0 ,  ,develop");
    assert_eq!(branches.len(), 3);
    assert!(branches.contains("main"));
    assert!(branches.contains("release/1.0"));
    assert!(branches.contains("develop"));
}

#[tokio::test]
async fn set_topics_normalizes_each_entry_and_drops_the_ones_left_empty() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, "team/proj").await;
    let long = "a".repeat(50);

    let (cas, topics) = set_topics(&ctx, &repo, &format!(" Rust! ,git-cli,   ,!!!,{long}"))
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);
    let expected: std::collections::BTreeSet<String> = ["rust", "git-cli", &"a".repeat(32)]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(topics, expected);
    assert_eq!(repo.remote.get_repo_config().await.unwrap().0.topics, expected);
}

#[tokio::test]
async fn set_labels_stores_name_color_pairs_last_duplicate_winning() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, "team/proj").await;

    let (_, labels) = set_labels(&ctx, &repo, "bug:#111111, enhancement:#a2eeef, bug:#d73a4a")
        .await
        .unwrap();
    let stored: Vec<(String, String)> = repo
        .remote
        .get_repo_config()
        .await
        .unwrap()
        .0
        .labels
        .into_iter()
        .map(|l| (l.name, l.color))
        .collect();
    assert_eq!(labels.len(), 2);
    assert_eq!(
        stored,
        [("bug", "#d73a4a"), ("enhancement", "#a2eeef")].map(|(n, c)| (n.to_string(), c.to_string()))
    );
}

#[tokio::test]
async fn set_labels_rejects_a_malformed_entry_and_keeps_the_stored_labels() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, "team/proj").await;
    let _ = set_labels(&ctx, &repo, "bug:#d73a4a").await.unwrap();

    for bad in ["bug:red", "bug:#zzzzzz", ":#d73a4a", "no-color"] {
        assert!(set_labels(&ctx, &repo, bad).await.is_err(), "{bad} was accepted");
    }
    assert_eq!(repo.remote.get_repo_config().await.unwrap().0.labels.len(), 1);
}

/// The bounds of the API's list. What an earlier version stored past them stays
/// editable.
#[tokio::test]
async fn set_labels_bounds_the_names_and_how_many_but_keeps_those_stored() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, "team/proj").await;
    let csv = |names: &[String]| {
        let entries: Vec<_> = names.iter().map(|name| format!("{name}:#d73a4a")).collect();
        entries.join(",")
    };
    let many = |count: usize| (0..count).map(|n| format!("l{n}")).collect::<Vec<_>>();
    let long = "x".repeat(101);

    for bad in [many(501), vec![long.clone()], vec!["a\u{1}b".to_string()]] {
        assert!(set_labels(&ctx, &repo, &csv(&bad)).await.is_err());
    }
    assert!(repo.remote.get_repo_config().await.unwrap().0.labels.is_empty());
    for good in [many(500), vec!["x".repeat(100)]] {
        let (cas, labels) = set_labels(&ctx, &repo, &csv(&good)).await.unwrap();
        assert_eq!((cas, labels.len()), (Cas::Ok, good.len()));
    }

    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    config.labels[0].name = long.clone();
    let (backend, uid) = (ctx.backend(), repo.uid.as_str());
    let cas = storage::settings::put_repo_config(backend.as_ref(), uid, &config, etag.as_deref(), &ctx.cipher);
    assert_eq!(cas.await.unwrap(), Cas::Ok);
    let beside = [long, "bug".to_string()];
    assert_eq!(set_labels(&ctx, &repo, &csv(&beside)).await.unwrap().1.len(), 2);
}

/// Whoever calls these without having looked at the config: an operator's
/// command, or a request the repo was archived under.
#[tokio::test]
async fn an_archived_repo_keeps_its_refs_and_default_branch() {
    use gitquarry_i18n::Locale;
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = gitquarry_test_support::repo(&ctx, "team/proj").await;
    let work = Work::new().await;
    let sha = work.commit(&[("f.txt", "1\n")], "first").await;
    gitquarry_test_support::git(work.path(), &["branch", "side"]).await;
    gitquarry_test_support::git(work.path(), &["tag", "v1"]).await;
    work.push(&resolved, "refs/heads/main").await;
    let (before, _) = resolved.remote.get_manifest().await.unwrap();
    gitquarry_test_support::set_archived(&ctx, &resolved, true).await;

    let git_dir = work.path().join(".git");
    let results = [
        (
            "default branch",
            set_default_branch(&resolved, "side", Locale::En).await,
        ),
        (
            "create tag",
            create_tag(&resolved, &git_dir, "v2", &sha, &RefActor::account("alice"), Locale::En).await,
        ),
        ("delete tag", delete_tag(&resolved, "v1", Locale::En).await),
        ("delete branch", delete_branch(&resolved, "side", Locale::En).await),
    ];
    let told = gitquarry_i18n::shared::repo::repo_is_archived(Locale::En);
    let accepted: Vec<_> = results
        .iter()
        .filter(|(_, result)| !result.as_ref().is_err_and(|e| e.to_string() == told))
        .collect();
    assert!(accepted.is_empty(), "not refused: {accepted:?}");
    let (after, _) = resolved.remote.get_manifest().await.unwrap();
    assert_eq!((after.refs, after.head), (before.refs, before.head));
}
