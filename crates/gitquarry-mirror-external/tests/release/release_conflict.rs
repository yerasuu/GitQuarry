//! A release changed on both sides, settled by the mirror's
//! `on_diverge.releases` level through the sweep, against `FakeGitHub`: the
//! losing version is kept in the link, the overwrite is audited, and a level
//! that can't decide leaves the conflict as `Manual` would.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::audit::format_unix_secs;
use gitquarry_forge_clients::github::GitHubForge;
use gitquarry_forge_clients::{Pacing, ReleaseApi, ReleaseFields};
use gitquarry_i18n::Locale;
use gitquarry_mirror_external::access::{
    ConflictPolicy, ExternalMirror, ExternalMirrorProvider, OnDiverge, ReleaseSyncState, SyncDirection,
};
use gitquarry_mirror_external::divergence::Side;
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{self, SyncTrigger};
use gitquarry_mirror_external::publish::MirrorToken;
use gitquarry_mirror_external::release_link::{self, ExternalReleaseLink};
use gitquarry_mirror_external::releases::{self, AUDIT_RELEASE_FORCE, ReleaseSide};
use gitquarry_test_support::fake_github::FakeGitHub;
use gitquarry_test_support::{Work, ctx, git};
use serde_json::json;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct World {
    _dir: tempfile::TempDir,
    _work: Work,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
    fake: FakeGitHub,
}

/// A repo with `main` and tag `v1`, mirrored both ways to the fake with
/// release sync on and `level` for releases.
async fn world(level: OnDiverge) -> World {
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
            on_diverge: ConflictPolicy {
                releases: level,
                ..ConflictPolicy::default()
            },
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

fn stamp(offset_secs: i64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    format_unix_secs(now.saturating_add_signed(offset_secs))
}

impl World {
    async fn sweep(&self) {
        engine::sync_repo_mirrors(&self.ctx, &self.repo, SyncTrigger::Sweep)
            .await
            .unwrap();
    }

    async fn pass(&self) -> releases::ReleaseReport {
        releases::sync_releases_once(&self.ctx, &self.repo, &self.mirror, SyncTrigger::Manual, 0)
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

    async fn local_release(&self, title: &str) {
        let _ = gitquarry_core::domain::release::create(
            &self.ctx,
            &self.repo,
            "v1",
            title,
            &format!("notes of {title}"),
            false,
            false,
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }

    async fn edit_local(&self, title: &str) {
        let _ = gitquarry_core::domain::release::edit(
            &self.repo,
            "v1",
            title,
            &format!("notes of {title}"),
            false,
            false,
            Locale::En,
        )
        .await
        .unwrap();
    }

    /// Sets this repo's last edit time of `v1` to `offset_secs` from now, or
    /// removes it as on a release written before it was recorded.
    async fn date_local_edit(&self, offset_secs: Option<i64>) {
        let (mut meta, etag) = self.repo.remote.get_release("v1").await.unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        meta.updated_at = offset_secs.map(|o| now.saturating_add_signed(o));
        let written = self.repo.remote.put_release(&meta, etag.as_deref()).await.unwrap();
        assert_eq!(written, Cas::Ok);
    }

    async fn local_title(&self) -> String {
        self.repo.remote.get_release("v1").await.unwrap().0.title
    }

    fn forge_title(&self) -> String {
        self.fake.releases()[0].body["name"].as_str().unwrap().to_string()
    }

    fn forge_id(&self) -> u64 {
        self.fake.releases()[0].id
    }

    fn forge(&self) -> GitHubForge {
        let pacing = Pacing {
            min_write_gap: Duration::ZERO,
            max_attempts: 1,
            max_inline_wait: Duration::from_secs(5),
        };
        GitHubForge::with_pacing(&self.fake.repo_url("acme", "demo"), &self.fake.token, pacing).unwrap()
    }

    async fn edit_forge(&self, title: &str) {
        self.forge()
            .update_release(self.forge_id(), &fields(title))
            .await
            .unwrap();
    }

    async fn link(&self) -> ExternalReleaseLink {
        release_link::get_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            &self.mirror.id,
            "v1",
        )
        .await
        .unwrap()
        .0
        .unwrap()
    }

    async fn audited(&self) -> Vec<String> {
        gitquarry_core::storage::audit::list_recent(&self.ctx.backend(), &self.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.action == AUDIT_RELEASE_FORCE)
            .map(|e| format!("{} {}", e.actor, e.detail.unwrap_or_default()))
            .collect()
    }

    /// `v1` published from here by one sweep, then edited on both sides.
    async fn changed_on_both_sides(&self) {
        self.local_release("One").await;
        self.sweep().await;
        assert_eq!(self.forge_title(), "One");
        self.edit_local("Local edit").await;
        self.edit_forge("Forge edit").await;
    }
}

#[tokio::test]
async fn local_wins_overwrites_the_forge_and_keeps_what_it_held() {
    let w = world(OnDiverge::LocalWins).await;
    w.changed_on_both_sides().await;
    let id = w.forge_id();

    w.sweep().await;

    assert_eq!(w.forge_title(), "Local edit");
    assert_eq!(w.local_title().await, "Local edit");
    let stored = w.stored().await;
    assert_eq!(stored.release_status.get("v1"), Some(&ReleaseSyncState::InSync));
    assert_eq!(stored.last_error, None);
    let kept = w.link().await.overwritten;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].side, Side::Remote);
    assert_eq!(kept[0].title, "Forge edit");
    assert_eq!(kept[0].notes, "notes of Forge edit");
    assert_eq!(kept[0].remote_id, id.to_string());
    assert_eq!(kept[0].policy, OnDiverge::LocalWins);
    let audited = w.audited().await;
    assert_eq!(audited.len(), 1, "{audited:?}");
    assert!(
        audited[0].starts_with(&format!("mirror:{} {}: release v1 on remote", w.mirror.id, w.mirror.id)),
        "{audited:?}"
    );
    assert!(audited[0].contains("local_wins"), "{audited:?}");
    // The edit was read again by id right before it was overwritten.
    let requests = w.fake.requests();
    let reread = requests
        .iter()
        .rposition(|r| r.method == "GET" && r.path.ends_with(&format!("/releases/{id}")))
        .unwrap();
    let patch = requests.iter().rposition(|r| r.method == "PATCH").unwrap();
    assert!(reread < patch);

    let report = w.pass().await;
    assert!(report.resolved.is_empty() && report.conflicts.is_empty(), "{report:?}");
}

#[tokio::test]
async fn remote_wins_overwrites_this_repo_and_keeps_what_it_held() {
    let w = world(OnDiverge::RemoteWins).await;
    w.changed_on_both_sides().await;

    let report = w.pass().await;

    assert_eq!(report.resolved, vec![("v1".to_string(), ReleaseSide::Local)]);
    assert_eq!(w.local_title().await, "Forge edit");
    assert_eq!(w.forge_title(), "Forge edit");
    let kept = w.link().await.overwritten;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].side, Side::Local);
    assert_eq!(kept[0].title, "Local edit");
    assert_eq!(kept[0].policy, OnDiverge::RemoteWins);
    assert!(w.audited().await[0].contains("release v1 on local"));

    // A user putting the kept version back is an ordinary one-sided edit.
    w.edit_local(&kept[0].title).await;
    let report = w.pass().await;
    assert_eq!(report.updated, vec![("v1".to_string(), ReleaseSide::Remote)]);
    assert_eq!(w.forge_title(), "Local edit");
}

#[tokio::test]
async fn a_forge_edit_after_the_listing_stops_local_wins_before_anything_is_written() {
    let w = world(OnDiverge::LocalWins).await;
    w.changed_on_both_sides().await;
    w.fake
        .set_release_field_after_next_list(w.forge_id(), "name", json!("Later forge edit"));

    let report = w.pass().await;

    assert!(report.resolved.is_empty(), "{report:?}");
    assert!(
        report.errors.iter().any(|(_, e)| e.contains("edited on the forge")),
        "{report:?}"
    );
    assert_eq!(w.forge_title(), "Later forge edit");
    assert!(w.link().await.overwritten.is_empty());
    assert!(w.audited().await.is_empty());
}

#[tokio::test]
async fn newest_wins_needs_edit_times_further_apart_than_the_tolerance() {
    let w = world(OnDiverge::NewestWins).await;
    w.sweep().await;
    // Created on each side on its own: no link, both just edited.
    w.local_release("Local").await;
    w.forge().create_release("v1", &fields("Forge")).await.unwrap();

    let report = w.pass().await;
    assert_eq!(report.conflicts, vec!["v1".to_string()], "{report:?}");

    w.fake
        .set_release_field(w.forge_id(), "updated_at", json!(stamp(-3600)));
    let report = w.pass().await;
    assert_eq!(report.resolved, vec![("v1".to_string(), ReleaseSide::Remote)]);
    assert_eq!(w.forge_title(), "Local");
    assert_eq!(w.link().await.overwritten[0].title, "Forge");
}

#[tokio::test]
async fn newest_wins_never_trusts_an_edit_time_in_the_future() {
    let w = world(OnDiverge::NewestWins).await;
    w.sweep().await;
    w.local_release("Local").await;
    w.date_local_edit(Some(-2 * 3600)).await;
    w.forge().create_release("v1", &fields("Forge")).await.unwrap();

    w.fake
        .set_release_field(w.forge_id(), "updated_at", json!(stamp(24 * 3600)));
    let report = w.pass().await;
    assert_eq!(report.conflicts, vec!["v1".to_string()], "{report:?}");
    assert_eq!(w.local_title().await, "Local");

    w.fake
        .set_release_field(w.forge_id(), "updated_at", json!(stamp(-3600)));
    let report = w.pass().await;
    assert_eq!(report.resolved, vec![("v1".to_string(), ReleaseSide::Local)]);
    assert_eq!(w.local_title().await, "Forge");
}

#[tokio::test]
async fn newest_wins_takes_the_later_local_edit_of_a_release_this_mirror_copied() {
    let w = world(OnDiverge::NewestWins).await;
    w.changed_on_both_sides().await;
    assert!(w.link().await.remote_is_copy);
    w.fake
        .set_release_field(w.forge_id(), "updated_at", json!(stamp(-3600)));

    let report = w.pass().await;

    assert_eq!(report.resolved, vec![("v1".to_string(), ReleaseSide::Remote)]);
    assert_eq!(w.forge_title(), "Local edit");
    assert_eq!(w.local_title().await, "Local edit");
}

#[tokio::test]
async fn newest_wins_takes_the_later_forge_edit_of_a_release_this_mirror_copied() {
    let w = world(OnDiverge::NewestWins).await;
    w.changed_on_both_sides().await;
    w.date_local_edit(Some(-3600)).await;

    let report = w.pass().await;

    assert_eq!(report.resolved, vec![("v1".to_string(), ReleaseSide::Local)]);
    assert_eq!(w.local_title().await, "Forge edit");
    assert_eq!(w.link().await.overwritten[0].title, "Local edit");
}

#[tokio::test]
async fn newest_wins_falls_back_to_creation_dates_without_both_edit_times() {
    let w = world(OnDiverge::NewestWins).await;
    w.sweep().await;
    w.local_release("Local").await;
    w.forge().create_release("v1", &fields("Forge")).await.unwrap();

    // A forge edit time alone decides nothing: both were created now.
    w.date_local_edit(None).await;
    w.fake
        .set_release_field(w.forge_id(), "updated_at", json!(stamp(-3600)));
    let report = w.pass().await;
    assert_eq!(report.conflicts, vec!["v1".to_string()], "{report:?}");

    // GitHub may answer `null`; the creation dates still decide.
    w.date_local_edit(Some(0)).await;
    w.fake
        .set_release_field(w.forge_id(), "updated_at", serde_json::Value::Null);
    w.fake
        .set_release_field(w.forge_id(), "published_at", json!(stamp(-3600)));
    let report = w.pass().await;
    assert_eq!(report.resolved, vec![("v1".to_string(), ReleaseSide::Remote)]);
    assert_eq!(w.forge_title(), "Local");
}

#[tokio::test]
async fn newest_wins_without_both_edit_times_decides_nothing_on_a_release_this_mirror_copied() {
    let w = world(OnDiverge::NewestWins).await;
    w.changed_on_both_sides().await;
    // The copy's date is the push's; an hour apart it would otherwise lose.
    w.fake
        .set_release_field(w.forge_id(), "updated_at", serde_json::Value::Null);
    w.fake
        .set_release_field(w.forge_id(), "published_at", json!(stamp(-3600)));

    let report = w.pass().await;

    assert_eq!(report.conflicts, vec!["v1".to_string()], "{report:?}");
    assert_eq!(w.forge_title(), "Forge edit");
    assert_eq!(w.local_title().await, "Local edit");
}

#[tokio::test]
async fn the_edit_time_is_not_part_of_what_a_linked_release_digests() {
    let w = world(OnDiverge::Manual).await;
    w.local_release("One").await;
    w.sweep().await;
    let link = w.link().await;

    // As a release stored before the field existed, then with another time.
    for offset in [None, Some(-3600)] {
        w.date_local_edit(offset).await;
        let report = w.pass().await;
        assert!(
            report.updated.is_empty() && report.conflicts.is_empty() && report.resolved.is_empty(),
            "{report:?}"
        );
        assert_eq!(w.link().await.local_digest, link.local_digest);
    }
}
