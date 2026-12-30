//! The release phase (§9.2) through the sweep that runs it, against
//! `FakeGitHub`: the ref phase pushes and pulls the tags over the fake's
//! smart-HTTP, then the release pass talks to its REST API.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::{Cas, REPOS_PREFIX};
use gitquarry_forge_clients::github::GitHubForge;
use gitquarry_forge_clients::{Pacing, ReleaseApi, ReleaseFields};
use gitquarry_i18n::Locale;
use gitquarry_mirror_external::access::{ExternalMirror, ExternalMirrorProvider, ReleaseSyncState, SyncDirection};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{self, SyncTrigger};
use gitquarry_mirror_external::notice::SyncNotice;
use gitquarry_mirror_external::publish::MirrorToken;
use gitquarry_mirror_external::release_link;
use gitquarry_mirror_external::releases::{self, ReleaseSide, ReleaseSkip};
use gitquarry_test_support::fake_github::FakeGitHub;
use gitquarry_test_support::interrupted::{archived_meanwhile, changed_meanwhile, deleted_meanwhile};
use gitquarry_test_support::{Work, ctx, git, store_mirror};
use std::time::Duration;

struct World {
    _dir: tempfile::TempDir,
    _work: Work,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
    fake: FakeGitHub,
}

/// A repo with `main` and tag `v1`, and a GitHub mirror of it on the fake
/// with release sync on.
async fn world(tag_patterns: &[&str]) -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, "team/proj").await;
    let work = Work::new().await;
    work.commit(&[("f.txt", "one\n")], "one").await;
    git(work.path(), &["tag", "v1"]).await;
    work.push(&repo, "refs/heads/main").await;

    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.push("http://127.0.0.1".to_string());
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();

    let fake = FakeGitHub::start("acme", "demo").await;
    let mirror = domain::create(
        &ctx,
        &repo.uid,
        ExternalMirror {
            remote_url: fake.repo_url("acme", "demo"),
            token: MirrorToken::new(fake.token.clone()),
            provider: ExternalMirrorProvider::GitHub,
            direction: SyncDirection::Bidirectional,
            enabled: true,
            sync_releases: true,
            label: "github".to_string(),
            tag_patterns: tag_patterns.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    World {
        _dir: dir,
        _work: work,
        ctx,
        repo,
        mirror,
        fake,
    }
}

fn fields(title: &str) -> ReleaseFields {
    ReleaseFields {
        title: title.to_string(),
        notes: format!("notes of {title}"),
        draft: false,
        prerelease: false,
    }
}

impl World {
    async fn sweep(&self) {
        engine::sync_repo_mirrors(&self.ctx, &self.repo, SyncTrigger::Sweep)
            .await
            .unwrap();
    }

    async fn pass(&self, trigger: SyncTrigger) -> releases::ReleaseReport {
        releases::sync_releases_once(&self.ctx, &self.repo, &self.mirror, trigger, 0)
            .await
            .unwrap()
    }

    async fn stored(&self) -> ExternalMirror {
        domain::get(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
            .unwrap()
            .0
    }

    async fn local_release(&self, tag: &str, title: &str, prerelease: bool) {
        let _ = gitquarry_core::domain::release::create(
            &self.ctx,
            &self.repo,
            tag,
            title,
            &format!("notes of {title}"),
            prerelease,
            false,
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }

    async fn local_title(&self, tag: &str) -> Option<String> {
        let (release, etag) = self.repo.remote.get_release(tag).await.unwrap();
        etag.map(|_| release.title)
    }

    async fn edit_local(&self, tag: &str, title: &str) {
        let _ = gitquarry_core::domain::release::edit(
            &self.repo,
            tag,
            title,
            &format!("notes of {title}"),
            false,
            false,
            Locale::En,
        )
        .await
        .unwrap();
    }

    fn forge(&self) -> GitHubForge {
        let pacing = Pacing {
            min_write_gap: Duration::ZERO,
            max_attempts: 1,
            max_inline_wait: Duration::from_secs(5),
        };
        GitHubForge::with_pacing(&self.fake.repo_url("acme", "demo"), &self.fake.token, pacing).unwrap()
    }

    /// Release writes the forge received: creates and edits.
    fn release_writes(&self) -> usize {
        self.fake
            .requests()
            .iter()
            .filter(|r| (r.method == "POST" || r.method == "PATCH") && r.path.contains("/releases"))
            .count()
    }

    fn tag_checks(&self, tag: &str) -> usize {
        self.fake
            .requests()
            .iter()
            .filter(|r| r.path.ends_with(&format!("/git/ref/tags/{tag}")))
            .count()
    }
}

#[tokio::test]
async fn a_local_release_is_published_once_and_then_left_alone() {
    let w = world(&[]).await;
    w.local_release("v1", "One", true).await;
    w.sweep().await;

    let remote = w.fake.releases();
    assert_eq!(remote.len(), 1);
    let body = &remote[0].body;
    assert_eq!(body["tag_name"], "v1");
    assert_eq!(body["name"], "One");
    assert_eq!(body["body"], "notes of One");
    assert_eq!(body["prerelease"], true);
    assert_eq!(body["make_latest"], "legacy");
    let post = w
        .fake
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path.ends_with("/releases"))
        .unwrap();
    let sent: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
    assert!(sent.get("target_commitish").is_none(), "sent: {sent}");
    let stored = w.stored().await;
    assert_eq!(stored.release_status.get("v1"), Some(&ReleaseSyncState::InSync));
    assert_eq!(stored.last_error, None);

    w.sweep().await;
    w.sweep().await;
    assert_eq!(w.release_writes(), 1, "an unchanged release was written again");
    let last_list = w
        .fake
        .requests()
        .into_iter()
        .rfind(|r| r.method == "GET" && r.path.ends_with("/releases"))
        .unwrap();
    assert_eq!(
        last_list.headers.get("if-none-match"),
        w.stored().await.release_list_etag.as_ref(),
        "a clean pass's list etag was not offered back"
    );
}

#[tokio::test]
async fn a_forge_release_is_imported_and_edits_flow_both_ways() {
    let w = world(&[]).await;
    w.sweep().await;
    let forge = w.forge();
    let created = forge.create_release("v1", &fields("From forge")).await.unwrap();

    w.sweep().await;
    let (imported, _etag) = w.repo.remote.get_release("v1").await.unwrap();
    assert_eq!(imported.title, "From forge");
    assert_eq!(imported.notes, "notes of From forge");
    assert_eq!(imported.created_by, format!("mirror:{}", w.mirror.id));
    assert_eq!(w.release_writes(), 1, "the import echoed back to the forge");

    w.edit_local("v1", "Local title").await;
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.updated, vec![("v1".to_string(), ReleaseSide::Remote)]);
    assert_eq!(w.fake.releases()[0].body["name"], "Local title");

    forge.update_release(created.id, &fields("Forge title")).await.unwrap();
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.updated, vec![("v1".to_string(), ReleaseSide::Local)]);
    assert_eq!(w.local_title("v1").await.as_deref(), Some("Forge title"));

    let writes = w.release_writes();
    let report = w.pass(SyncTrigger::Sweep).await;
    assert!(report.updated.is_empty() && report.created.is_empty(), "{report:?}");
    assert_eq!(w.release_writes(), writes);
}

#[tokio::test]
async fn a_forge_release_with_oversized_text_is_skipped_not_imported() {
    use gitquarry_core::domain::release::{MAX_NOTES_BYTES, MAX_TITLE_BYTES};
    let w = world(&[]).await;
    w.sweep().await;
    let forge = w.forge();
    let huge_notes = ReleaseFields {
        notes: "n".repeat(MAX_NOTES_BYTES + 1),
        ..fields("Big notes")
    };
    forge.create_release("v1", &huge_notes).await.unwrap();

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.skipped,
        vec![("v1".to_string(), ReleaseSkip::TooLarge)],
        "{report:?}"
    );
    assert!(report.errors.is_empty());
    assert_eq!(w.local_title("v1").await, None);
    match w.stored().await.release_status.get("v1") {
        Some(ReleaseSyncState::Skipped(why)) => assert!(why.contains("size limit"), "{why}"),
        other => panic!("{other:?}"),
    }

    // The same release with a sane body imports on the next pass.
    let id = w.fake.releases()[0].body["id"].as_u64().unwrap();
    let long_title = ReleaseFields {
        title: "t".repeat(MAX_TITLE_BYTES + 1),
        ..fields("x")
    };
    forge.update_release(id, &long_title).await.unwrap();
    let report = w.pass(SyncTrigger::Manual).await;
    assert_eq!(
        report.skipped,
        vec![("v1".to_string(), ReleaseSkip::TooLarge)],
        "{report:?}"
    );
    forge.update_release(id, &fields("Fine")).await.unwrap();
    let report = w.pass(SyncTrigger::Manual).await;
    assert_eq!(
        report.created,
        vec![("v1".to_string(), ReleaseSide::Local)],
        "{report:?}"
    );
    assert_eq!(w.local_title("v1").await.as_deref(), Some("Fine"));
}

#[tokio::test]
async fn a_release_deleted_on_the_forge_after_its_publishing_pass_is_seen_deleted() {
    let w = world(&[]).await;
    w.sweep().await;
    w.local_release("v1", "One", false).await;
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.created, vec![("v1".to_string(), ReleaseSide::Remote)]);
    // Back to the list the publishing pass read before its own create.
    let id = w.fake.releases()[0].id;
    w.forge().delete_release(id).await.unwrap();

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.skipped,
        vec![("v1".to_string(), ReleaseSkip::DeletedOn(ReleaseSide::Remote))],
        "a 304 for the list before the pass's own write hid the deletion"
    );
}

#[tokio::test]
async fn a_release_changed_on_both_sides_is_left_alone_and_reported() {
    let w = world(&[]).await;
    w.local_release("v1", "One", false).await;
    w.sweep().await;
    let id = w.fake.releases()[0].id;

    w.edit_local("v1", "Local edit").await;
    w.forge().update_release(id, &fields("Forge edit")).await.unwrap();
    w.sweep().await;

    assert_eq!(w.local_title("v1").await.as_deref(), Some("Local edit"));
    assert_eq!(w.fake.releases()[0].body["name"], "Forge edit");
    let stored = w.stored().await;
    assert!(
        matches!(stored.release_status.get("v1"), Some(ReleaseSyncState::Skipped(_))),
        "{:?}",
        stored.release_status
    );
    assert!(
        stored
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("changed on both sides"),
        "{:?}",
        stored.last_error
    );
}

#[tokio::test]
async fn a_forge_edit_between_the_listing_and_the_push_is_not_overwritten() {
    let w = world(&[]).await;
    w.local_release("v1", "One", false).await;
    w.sweep().await;
    let id = w.fake.releases()[0].id;

    w.edit_local("v1", "Local edit").await;
    w.fake
        .set_release_field_after_next_list(id, "name", serde_json::json!("Forge edit"));
    let report = w.pass(SyncTrigger::Sweep).await;

    assert!(report.updated.is_empty(), "{report:?}");
    assert!(
        report
            .errors
            .iter()
            .any(|(tag, e)| tag == "v1" && e.contains("edited on the forge")),
        "{report:?}"
    );
    assert_eq!(w.fake.releases()[0].body["name"], "Forge edit");
    assert!(!w.fake.requests().iter().any(|r| r.method == "PATCH"));

    let report = w.pass(SyncTrigger::Manual).await;
    assert_eq!(report.conflicts, vec!["v1".to_string()], "{report:?}");
}

#[tokio::test]
async fn a_release_on_a_tag_the_mirror_does_not_sync_is_not_imported() {
    let w = world(&["v1"]).await;
    w.sweep().await;
    git(&w.fake.git_dir, &["tag", "v9", "main"]).await;
    w.forge().create_release("v9", &fields("Nine")).await.unwrap();

    w.sweep().await;

    assert_eq!(w.local_title("v9").await, None);
    let stored = w.stored().await;
    assert!(
        matches!(stored.release_status.get("v9"), Some(ReleaseSyncState::Skipped(_))),
        "{:?}",
        stored.release_status
    );
    assert_eq!(stored.last_error, None, "a skip is not a failure");
}

#[tokio::test]
async fn a_rate_limited_listing_postpones_the_pass() {
    let w = world(&[]).await;
    w.sweep().await;
    w.local_release("v1", "One", false).await;

    w.fake.limit_next(3600);
    let report = w.pass(SyncTrigger::Sweep).await;
    assert!(report.postponed.is_some(), "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(w.fake.releases().is_empty());

    let asked = w.fake.requests().len();
    let report = w.pass(SyncTrigger::Sweep).await;
    assert!(report.postponed.is_some(), "{report:?}");
    assert_eq!(w.fake.requests().len(), asked, "the limited forge was asked again");

    let report = w.pass(SyncTrigger::Manual).await;
    assert_eq!(report.created, vec![("v1".to_string(), ReleaseSide::Remote)]);
}

#[tokio::test]
async fn a_rate_limit_holds_back_the_next_sweeps_until_a_manual_sync_finds_it_lifted() {
    let w = world(&[]).await;
    w.sweep().await;
    let api_requests = || {
        let requests = w.fake.requests();
        requests.iter().filter(|r| r.path.starts_with("/api/v3/")).count()
    };

    // Through the pass alone: a sweep's own first request is git's.
    w.fake.limit_next(3600);
    w.pass(SyncTrigger::Sweep).await;
    let asked = api_requests();
    w.sweep().await;
    let limited = w.stored().await.last_error;
    assert!(
        limited.as_deref().is_some_and(|e| e.contains("rate limit")),
        "{limited:?}"
    );

    w.sweep().await;
    assert_eq!(api_requests(), asked, "the limited forge was asked again");
    assert_eq!(w.stored().await.last_error, limited, "the wait is no longer shown");

    engine::sync_one_mirror_now(&w.ctx, &w.repo, &w.mirror).await.unwrap();
    assert_eq!(w.stored().await.last_error, None);
    let asked = api_requests();
    w.sweep().await;
    assert!(
        api_requests() > asked,
        "the limit still holds after a sync that got through"
    );
}

#[tokio::test]
async fn a_failing_release_backs_off_until_a_manual_sync() {
    let w = world(&[]).await;
    w.sweep().await;
    w.local_release("v1", "One", false).await;
    // The forge loses the tag after the ref phase saw it in sync, so the
    // create is refused before anything is written.
    git(&w.fake.git_dir, &["tag", "-d", "v1"]).await;

    let first = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(first.errors.len(), 1, "{first:?}");
    assert!(!first.errors[0].1.contains(&w.fake.token));
    let second = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(second.errors.len(), 1, "the first failure is retried on the next sweep");
    assert_eq!(w.tag_checks("v1"), 2);

    let third = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(third.backing_off, vec!["v1".to_string()]);
    assert_eq!(w.tag_checks("v1"), 2, "a release backing off was tried");
    let (link, _etag) =
        release_link::get_release_link(w.ctx.backend().as_ref(), &w.ctx.cipher, &w.repo.uid, &w.mirror.id, "v1")
            .await
            .unwrap();
    let link = link.unwrap();
    assert_eq!(link.attempts, 2);
    assert!(link.local_digest.is_empty(), "a failed create left a tombstone");
    assert!(matches!(
        w.stored().await.release_status.get("v1"),
        Some(ReleaseSyncState::Error(_))
    ));

    let manual = w.pass(SyncTrigger::Manual).await;
    assert_eq!(manual.errors.len(), 1);
    assert_eq!(w.tag_checks("v1"), 3);
    assert!(w.fake.releases().is_empty());
}

#[tokio::test]
async fn releases_never_sync_before_serving() {
    let w = world(&[]).await;
    w.sweep().await;
    w.local_release("v1", "One", false).await;

    engine::sync_repo_mirrors(&w.ctx, &w.repo, SyncTrigger::PreServe)
        .await
        .unwrap();
    assert!(w.fake.releases().is_empty());
    assert!(
        releases::sync_releases_once(&w.ctx, &w.repo, &w.mirror, SyncTrigger::PreServe, 0)
            .await
            .is_err()
    );
}

/// A mirror stored with release sync on a provider that has no release API
/// (validation refuses it now; an older record can still hold it) reports
/// that without stopping its refs from syncing.
#[tokio::test]
async fn an_other_provider_reports_unsupported_and_still_syncs_refs() {
    let w = world(&[]).await;
    let (mut mirror, etag) = domain::get(&w.ctx, &w.repo.uid, &w.mirror.id).await.unwrap().unwrap();
    mirror.provider = ExternalMirrorProvider::Other;
    let cas = s3db::Collection::new_owned(format!("{REPOS_PREFIX}/{}/mirrors", w.repo.uid))
        .put(
            w.ctx.backend().as_ref(),
            &w.ctx.cipher,
            &mirror.id,
            &mirror,
            Some(&etag),
        )
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);

    w.sweep().await;

    let tags = git(&w.fake.git_dir, &["tag", "--list"]).await;
    assert!(tags.lines().any(|t| t == "v1"), "refs stopped syncing: {tags:?}");
    let stored = w.stored().await;
    assert!(
        stored.last_error.as_deref().unwrap_or("").contains("not supported"),
        "{:?}",
        stored.last_error
    );
    let report = releases::sync_releases_once(&w.ctx, &w.repo, &mirror, SyncTrigger::Sweep, 0)
        .await
        .unwrap();
    assert!(report.unsupported.is_some());
}

impl World {
    /// Points the forge's `reference` at a commit of its own, unrelated to
    /// anything here.
    async fn move_forge_ref(&self, reference: &str) -> String {
        let old = git(&self.fake.git_dir, &["rev-parse", reference]).await;
        let tree = git(&self.fake.git_dir, &["mktree"]).await;
        let commit = git(&self.fake.git_dir, &["commit-tree", tree.trim(), "-m", "elsewhere"]).await;
        git(&self.fake.git_dir, &["update-ref", reference, commit.trim()]).await;
        old.trim().to_string()
    }

    async fn set_direction(&self, direction: SyncDirection) {
        let (mut mirror, etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
            .unwrap();
        mirror.direction = direction;
        assert_eq!(
            domain::update(&self.ctx, &self.repo.uid, &mirror, &etag).await.unwrap(),
            Cas::Ok
        );
    }

    async fn add_local_asset(&self, name: &str, bytes: &[u8]) {
        use sha2::{Digest, Sha256};
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let sha256: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        let _ = gitquarry_core::domain::release::add_asset(
            &self.ctx,
            &self.repo,
            gitquarry_core::domain::release::NewAsset {
                tag: "v1",
                filename: name,
                source: file.path(),
                size: bytes.len() as u64,
                sha256: &sha256,
                uploaded_by: "alice",
                signature: None,
                locale: Locale::En,
            },
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_linked_release_waits_while_its_tag_points_elsewhere_on_the_forge() {
    let w = world(&[]).await;
    w.local_release("v1", "One", false).await;
    w.sweep().await;
    let id = w.fake.releases()[0].id;
    let synced_sha = w.move_forge_ref("refs/tags/v1").await;
    w.add_local_asset("app.bin", b"built from the tag here").await;

    // Unedited, edited here, edited there: nothing crosses either way.
    w.sweep().await;
    w.edit_local("v1", "Local edit").await;
    w.sweep().await;
    assert_eq!(w.fake.releases()[0].body["name"], "One");
    w.edit_local("v1", "One").await;
    w.forge().update_release(id, &fields("Forge edit")).await.unwrap();
    w.sweep().await;
    assert_eq!(w.local_title("v1").await.as_deref(), Some("One"));
    assert!(
        w.fake.assets().is_empty(),
        "an asset crossed to another commit's release"
    );
    match w.stored().await.release_status.get("v1") {
        Some(ReleaseSyncState::Skipped(why)) => assert!(why.contains("tag not synced"), "{why}"),
        other => panic!("{other:?}"),
    }

    git(&w.fake.git_dir, &["update-ref", "refs/tags/v1", &synced_sha]).await;
    w.sweep().await;
    assert_eq!(w.local_title("v1").await.as_deref(), Some("Forge edit"));
    assert_eq!(w.fake.assets().len(), 1);
    assert_eq!(
        w.stored().await.release_status.get("v1"),
        Some(&ReleaseSyncState::InSync)
    );
}

#[tokio::test]
async fn a_draft_is_pushed_and_imported_as_a_draft() {
    let w = world(&[]).await;
    let _ = gitquarry_core::domain::release::create(
        &w.ctx,
        &w.repo,
        "v1",
        "Draft here",
        "notes",
        false,
        true,
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    w.sweep().await;
    assert_eq!(w.fake.releases()[0].body["draft"], true);

    let w = world(&[]).await;
    w.sweep().await;
    let draft = ReleaseFields {
        draft: true,
        ..fields("Draft there")
    };
    w.forge().create_release("v1", &draft).await.unwrap();
    w.sweep().await;
    let (imported, etag) = w.repo.remote.get_release("v1").await.unwrap();
    assert!(etag.is_some() && imported.is_draft, "{imported:?}");
    assert_eq!(imported.title, "Draft there");
}

#[tokio::test]
async fn a_push_only_mirror_never_writes_releases_here() {
    let w = world(&[]).await;
    w.set_direction(SyncDirection::PushOnly).await;
    w.sweep().await;
    let id = w.forge().create_release("v1", &fields("Forge only")).await.unwrap().id;

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.skipped,
        vec![("v1".to_string(), ReleaseSkip::Direction(ReleaseSide::Local))]
    );
    assert_eq!(w.local_title("v1").await, None);

    w.forge().delete_release(id).await.unwrap();
    w.local_release("v1", "One", false).await;
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.created, vec![("v1".to_string(), ReleaseSide::Remote)]);
    let id = w.fake.releases()[0].id;
    w.forge().update_release(id, &fields("Forge edit")).await.unwrap();
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.skipped,
        vec![("v1".to_string(), ReleaseSkip::Direction(ReleaseSide::Local))]
    );
    assert_eq!(w.local_title("v1").await.as_deref(), Some("One"));
}

#[tokio::test]
async fn a_pull_only_mirror_never_writes_releases_on_the_forge() {
    let w = world(&[]).await;
    w.sweep().await;
    w.set_direction(SyncDirection::PullOnly).await;
    w.local_release("v1", "Local only", false).await;

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.skipped,
        vec![("v1".to_string(), ReleaseSkip::Direction(ReleaseSide::Remote))]
    );
    assert_eq!(w.release_writes(), 0);

    gitquarry_core::domain::release::delete(&w.repo, "v1").await.unwrap();
    w.forge().create_release("v1", &fields("From forge")).await.unwrap();
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.created, vec![("v1".to_string(), ReleaseSide::Local)]);
    let writes = w.release_writes();
    w.edit_local("v1", "Local edit").await;
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.skipped,
        vec![("v1".to_string(), ReleaseSkip::Direction(ReleaseSide::Remote))]
    );
    assert_eq!(w.release_writes(), writes);
}

#[tokio::test]
async fn sync_now_syncs_releases_even_when_a_branch_diverged() {
    let w = world(&[]).await;
    w.sweep().await;
    w.move_forge_ref("refs/heads/main").await;
    w.local_release("v1", "One", false).await;

    let error = engine::sync_one_mirror_now(&w.ctx, &w.repo, &w.mirror)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("refs/heads/main"), "{error:#}");
    assert_eq!(w.stored().await.last_error, Some(error.to_string()));
    assert_eq!(w.fake.releases().len(), 1, "the diverged branch held the releases back");
}

/// An archived repo takes no release change, from a mirror either (#1167):
/// both ways wait, the mirror says why, and they carry on once it is
/// unarchived.
#[tokio::test]
async fn an_archived_repo_syncs_no_release_until_it_is_unarchived() {
    let w = world(&[]).await;
    w.local_release("v1", "One", false).await;
    w.sweep().await;
    let id = w.fake.releases()[0].body["id"].as_u64().unwrap();
    w.forge().update_release(id, &fields("Forge edit")).await.unwrap();
    gitquarry_test_support::set_archived(&w.ctx, &w.repo, true).await;
    w.sweep().await;
    assert_eq!(w.local_title("v1").await.as_deref(), Some("One"));
    let told = w.stored().await.last_error.unwrap_or_default();
    assert!(told.contains("archived"), "{told}");
    let now = engine::sync_one_mirror_now(&w.ctx, &w.repo, &w.mirror).await;
    assert!(now.unwrap_err().to_string().contains("archived"));
    assert_eq!(w.local_title("v1").await.as_deref(), Some("One"));

    gitquarry_test_support::set_archived(&w.ctx, &w.repo, false).await;
    w.sweep().await;
    assert_eq!(w.local_title("v1").await.as_deref(), Some("Forge edit"));
    assert_eq!(w.stored().await.last_error, None);
}

/// The release left over is no failure, which would make it wait longer.
#[tokio::test]
async fn a_repo_archived_during_the_sweep_publishes_no_further_release() {
    let w = world(&[]).await;
    git(w._work.path(), &["tag", "v2"]).await;
    w._work.push(&w.repo, "refs/heads/main").await;
    w.local_release("v1", "One", false).await;
    w.local_release("v2", "Two", false).await;
    let scratch = tempfile::tempdir().unwrap();
    let fake = w.fake.clone();
    let (server, repo, archiving) =
        archived_meanwhile(&w.ctx, &w.repo.uid, scratch.path(), move || !fake.releases().is_empty());

    engine::sync_repo_mirrors(&server, &repo, SyncTrigger::Sweep)
        .await
        .unwrap();

    assert!(archiving.happened().await);
    assert_eq!(w.fake.releases().len(), 1);
    let stored = w.stored().await;
    assert_eq!(stored.last_notice, Some(SyncNotice::Archived));
    assert_eq!(stored.release_status.get("v2"), None);

    gitquarry_test_support::set_archived(&w.ctx, &w.repo, false).await;
    w.sweep().await;
    assert_eq!(w.fake.releases().len(), 2);
    assert_eq!(w.stored().await.last_error, None);
}

#[tokio::test]
async fn a_repo_deleted_during_the_sweep_publishes_no_further_release() {
    let w = world(&[]).await;
    git(w._work.path(), &["tag", "v2"]).await;
    w._work.push(&w.repo, "refs/heads/main").await;
    w.local_release("v1", "One", false).await;
    w.local_release("v2", "Two", false).await;
    let scratch = tempfile::tempdir().unwrap();
    let fake = w.fake.clone();
    let (server, repo, deleting) =
        deleted_meanwhile(&w.ctx, &w.repo.uid, scratch.path(), move || !fake.releases().is_empty());

    engine::sync_repo_mirrors(&server, &repo, SyncTrigger::Sweep)
        .await
        .unwrap();

    assert!(deleting.happened().await);
    assert_eq!(w.fake.releases().len(), 1);
    let stored = w.stored().await;
    assert_eq!(stored.last_notice, Some(SyncNotice::Deleted));
    assert_eq!(stored.release_status.get("v2"), None);

    gitquarry_core::domain::repo::restore(&w.ctx, &w.repo).await.unwrap();
    w.sweep().await;
    assert_eq!(w.fake.releases().len(), 2);
    assert_eq!(w.stored().await.last_error, None);
}

#[tokio::test]
async fn release_sync_turned_off_during_the_sweep_publishes_no_further_release() {
    let w = world(&[]).await;
    git(w._work.path(), &["tag", "v2"]).await;
    w._work.push(&w.repo, "refs/heads/main").await;
    w.local_release("v1", "One", false).await;
    w.local_release("v2", "Two", false).await;
    let scratch = tempfile::tempdir().unwrap();
    let fake = w.fake.clone();
    let id = w.mirror.id.clone();
    let (server, repo, turned_off) = changed_meanwhile(
        &w.ctx,
        &w.repo.uid,
        scratch.path(),
        move || !fake.releases().is_empty(),
        |ctx, repo| async move {
            let (mut mirror, _etag) = domain::get(&ctx, &repo.uid, &id).await.unwrap().unwrap();
            mirror.sync_releases = false;
            store_mirror(&ctx, &repo.uid, &id, &mirror).await;
        },
    );

    engine::sync_repo_mirrors(&server, &repo, SyncTrigger::Sweep)
        .await
        .unwrap();

    assert!(turned_off.happened().await);
    assert_eq!(w.fake.releases().len(), 1);
    assert_eq!(w.stored().await.release_status.get("v2"), None);
}
