//! Automatic resolution of diverged refs by the mirror's conflict level
//! (#298), against a plain bare repo standing in for the forge: each level
//! on branches and tags, the record, audit and restore every automatic force
//! leaves, and what no level ever touches (`Manual`, protected refs, `HEAD`,
//! the pre-serve sync, past the force cap).

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::audit::AuditEntry;
use gitquarry_mirror_external::access::{ExternalMirror, OnDiverge, RefStatusReason, RefSyncStatus};
use gitquarry_mirror_external::divergence::Side;
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{SyncReport, SyncTrigger, sync_mirror_once};
use gitquarry_mirror_external::force::{
    AUDIT_REF_FORCE, ForceRestoreRequest, ForcedOverwrite, ForcedStatus, MAX_FORCES_PER_WINDOW, list_forced,
    restore_overwritten, restore_points,
};
use gitquarry_test_support::{Work, ctx, git};
use s3db::{CacheConfig, CachedBackend};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const MAIN: &str = "refs/heads/main";
const REPO: &str = "alice/conflicts";

fn branch(name: &str) -> String {
    format!("refs/heads/{name}")
}

fn tag(name: &str) -> String {
    format!("refs/tags/{name}")
}

/// A date in git's internal format, `secs` after 2023-11-14.
fn date(secs: i64) -> String {
    format!("{} +0000", 1_700_000_000 + secs)
}

/// `git args` in `dir` with both dates set to `when`, so commits and tag
/// objects carry a date the test chose rather than the second it ran in.
async fn git_at(dir: &Path, when: &str, args: &[&str]) -> String {
    let out = tokio::process::Command::new("git")
        .current_dir(dir)
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test Author")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test Author")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_AUTHOR_DATE", when)
        .env("GIT_COMMITTER_DATE", when)
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repo and a bare repo standing in for the forge, both at `main` = `base`
/// and nothing else. Local-side history is made in `lw` and pushed into the
/// repo; forge-side history in `fw` and pushed to `target`, so neither side
/// holds what only the other made.
struct World {
    _root: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror_id: String,
    lw: Work,
    fw: Work,
    _target_dir: tempfile::TempDir,
    target: PathBuf,
    base: String,
}

impl World {
    async fn new(configure: impl FnOnce(&mut ExternalMirror)) -> World {
        let lw = Work::new().await;
        let base = lw.commit(&[("f.txt", "base\n")], "base").await;
        let root = tempfile::tempdir().unwrap();
        let ctx = ctx(root.path());
        let repo = gitquarry_test_support::repo(&ctx, REPO).await;
        lw.push(&repo, MAIN).await;

        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.git");
        git(
            target_dir.path(),
            &["clone", "-q", "--bare", &lw.path().to_string_lossy(), "target.git"],
        )
        .await;
        let fw = Work::new().await;
        git(fw.path(), &["fetch", "-q", &lw.path().to_string_lossy(), "main"]).await;
        git(fw.path(), &["checkout", "-q", "-B", "main", "FETCH_HEAD"]).await;

        let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
            .await
            .unwrap();
        settings.mirror_extra_hosts.push("example.invalid".to_string());
        let _ = gitquarry_core::storage::settings::put_settings(
            ctx.backend().as_ref(),
            &settings,
            etag.as_deref(),
            &ctx.cipher,
        )
        .await
        .unwrap();
        let mut mirror = ExternalMirror {
            remote_url: "https://example.invalid/acme/target.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new("t".to_string()),
            enabled: true,
            label: "target".to_string(),
            ..Default::default()
        };
        configure(&mut mirror);
        let mirror = domain::create(&ctx, &repo.uid, mirror).await.unwrap();
        World {
            _root: root,
            ctx,
            repo,
            mirror_id: mirror.id,
            lw,
            fw,
            _target_dir: target_dir,
            target,
            base,
        }
    }

    /// The mirror as stored, pointed at the bare repo.
    async fn mirror(&self) -> ExternalMirror {
        let (mut mirror, _etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .unwrap();
        mirror.remote_url = self.target.to_string_lossy().to_string();
        mirror
    }

    async fn sync_as(&self, trigger: SyncTrigger) -> SyncReport {
        sync_mirror_once(&self.ctx, &self.repo, &self.mirror().await, trigger)
            .await
            .unwrap()
    }

    async fn sync(&self) -> SyncReport {
        self.sync_as(SyncTrigger::Sweep).await
    }

    /// Branch `name` here: `base` plus one commit dated `when`.
    async fn local_branch(&self, name: &str, when: &str) -> String {
        let sha = self.commit_on(self.lw.path(), name, when, "local").await;
        git(self.lw.path(), &["checkout", "-q", "main"]).await;
        self.lw.push(&self.repo, MAIN).await;
        sha
    }

    /// Branch `name` on the forge: `base` plus one commit dated `when`.
    async fn forge_branch(&self, name: &str, when: &str) -> String {
        let sha = self.commit_on(self.fw.path(), name, when, "forge").await;
        git(self.fw.path(), &["checkout", "-q", "main"]).await;
        let spec = format!("+{0}:{0}", branch(name));
        git(self.fw.path(), &["push", "-q", &self.target.to_string_lossy(), &spec]).await;
        sha
    }

    async fn commit_on(&self, dir: &Path, name: &str, when: &str, side: &str) -> String {
        git(dir, &["checkout", "-q", "-B", name, &self.base]).await;
        std::fs::write(dir.join("g.txt"), format!("{side} {name}\n")).unwrap();
        git(dir, &["add", "-A"]).await;
        git_at(dir, when, &["commit", "-q", "-m", &format!("{side} {name}")]).await;
        git(dir, &["rev-parse", "HEAD"]).await
    }

    /// Annotated tag `name` on `base` here, tagged at `when`.
    async fn local_tag(&self, name: &str, when: &str) -> String {
        git_at(
            self.lw.path(),
            when,
            &["tag", "-f", "-a", "-m", "local", name, &self.base],
        )
        .await;
        self.lw.push(&self.repo, MAIN).await;
        git(self.lw.path(), &["rev-parse", &tag(name)]).await
    }

    /// Annotated tag `name` on `base` on the forge, tagged at `when`.
    async fn forge_tag(&self, name: &str, when: &str) -> String {
        git_at(
            self.fw.path(),
            when,
            &["tag", "-f", "-a", "-m", "forge", name, &self.base],
        )
        .await;
        let spec = format!("+{0}:{0}", tag(name));
        git(self.fw.path(), &["push", "-q", &self.target.to_string_lossy(), &spec]).await;
        git(self.fw.path(), &["rev-parse", &tag(name)]).await
    }

    async fn local(&self, ref_name: &str) -> Option<String> {
        self.repo
            .remote
            .get_manifest()
            .await
            .unwrap()
            .0
            .refs
            .get(ref_name)
            .cloned()
    }

    async fn remote(&self, ref_name: &str) -> Option<String> {
        gitquarry_mirror_external::git_remote::list_refs_with_sha(&self.target)
            .await
            .unwrap()
            .remove(ref_name)
    }

    async fn state(&self, ref_name: &str) -> (Option<RefSyncStatus>, Option<RefStatusReason>) {
        let mirror = self.mirror().await;
        (
            mirror.ref_status.get(ref_name).cloned(),
            mirror.ref_status_reasons.get(ref_name).copied(),
        )
    }

    async fn records(&self) -> Vec<ForcedOverwrite> {
        list_forced(&self.ctx, &self.repo.uid, &self.mirror_id).await.unwrap()
    }

    async fn record(&self, ref_name: &str) -> ForcedOverwrite {
        let mut found: Vec<_> = self
            .records()
            .await
            .into_iter()
            .filter(|r| r.ref_name == ref_name)
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
        found.remove(0)
    }

    async fn audited(&self) -> Vec<AuditEntry> {
        gitquarry_core::storage::audit::list_recent(&self.ctx.backend(), &self.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.action == AUDIT_REF_FORCE)
            .collect()
    }

    async fn restore(&self, record: &ForcedOverwrite) {
        restore_overwritten(
            &self.ctx,
            &self.repo,
            &self.mirror().await,
            ForceRestoreRequest {
                side: record.side,
                ref_name: &record.ref_name,
                overwritten_sha: &record.overwritten_sha,
            },
            "alice",
        )
        .await
        .unwrap();
    }

    /// The same bucket as a server sees it that has just read the repo's config, its
    /// refs and the forced overwrites: its cache goes on answering with them, whatever
    /// another process writes.
    async fn server(&self) -> (AppContext, ResolvedRepo) {
        let mut config = CacheConfig::default();
        config.ttl = Duration::from_secs(60 * 60);
        let server = AppContext {
            backend: Arc::new(CachedBackend::new(self.ctx.backend(), config)),
            ..ctx(&self._root.path().join("server"))
        };
        let repo = server.resolve_repo(REPO).await.unwrap().unwrap();
        repo.remote.get_repo_config().await.unwrap();
        repo.remote.get_manifest().await.unwrap();
        list_forced(&server, &repo.uid, &self.mirror_id).await.unwrap();
        (server, repo)
    }

    async fn protect(&self, branch: Option<&str>, tag: Option<&str>) {
        let (mut config, etag) = self.repo.remote.get_repo_config().await.unwrap();
        config.protected_branches.extend(branch.map(ToString::to_string));
        config.protected_tags.extend(tag.map(ToString::to_string));
        let _ = gitquarry_core::storage::settings::put_repo_config(
            self.ctx.backend().as_ref(),
            self.repo.uid.as_str(),
            &config,
            etag.as_deref(),
            &self.ctx.cipher,
        )
        .await
        .unwrap();
    }
}

fn sorted(mut refs: Vec<String>) -> Vec<String> {
    refs.sort();
    refs
}

/// `LocalWins` pushes this repo's branch and tag over the forge's with a
/// record each, audited as the mirror and as automatic; the overwritten shas
/// come back with a restore, and the next sweep doesn't redo what the user
/// undid. A tag that moved on one side only stays `move_tags`'s business.
#[tokio::test]
async fn local_wins_overwrites_the_forge_recoverably_and_respects_a_restore() {
    let w = World::new(|m| {
        m.on_diverge.branches = OnDiverge::LocalWins;
        m.on_diverge.tags = OnDiverge::LocalWins;
    })
    .await;
    w.local_tag("one-side", &date(0)).await;
    assert_eq!(w.sync().await.pushed, 1);
    let moved_here = w.local_tag("one-side", &date(5)).await;
    let one_side_there = w.remote(&tag("one-side")).await.unwrap();

    let local_feature = w.local_branch("feature", &date(10)).await;
    let forge_feature = w.forge_branch("feature", &date(20)).await;
    let local_tag = w.local_tag("v1", &date(10)).await;
    let forge_tag = w.forge_tag("v1", &date(20)).await;

    let report = w.sync().await;

    assert_eq!(sorted(report.resolved.clone()), [branch("feature"), tag("v1")]);
    assert_eq!(report.diverged, [tag("one-side")]);
    assert_eq!(report.errors, []);
    assert_eq!(w.remote(&branch("feature")).await, Some(local_feature.clone()));
    assert_eq!(w.remote(&tag("v1")).await, Some(local_tag.clone()));
    assert_eq!(w.local(&branch("feature")).await, Some(local_feature.clone()));
    assert_eq!(w.remote(&tag("one-side")).await, Some(one_side_there));
    assert_eq!(w.local(&tag("one-side")).await, Some(moved_here));
    assert_eq!(
        w.state(&tag("one-side")).await,
        (Some(RefSyncStatus::Diverged), Some(RefStatusReason::TagMoved))
    );
    let actor = format!("mirror:{}", w.mirror_id);
    for (ref_name, overwritten, written) in [
        (branch("feature"), &forge_feature, &local_feature),
        (tag("v1"), &forge_tag, &local_tag),
    ] {
        let record = w.record(&ref_name).await;
        assert_eq!(record.side, Side::Remote, "{ref_name}");
        assert_eq!(&record.overwritten_sha, overwritten, "{ref_name}");
        assert_eq!(&record.written_sha, written, "{ref_name}");
        assert_eq!(record.forced_by, actor);
        assert_eq!(record.policy, Some(OnDiverge::LocalWins));
        assert_eq!(w.state(&ref_name).await, (Some(RefSyncStatus::InSync), None));
        assert_eq!(w.mirror().await.last_synced.get(&ref_name), Some(written));
    }
    let audit = w.audited().await;
    assert_eq!(audit.len(), 2);
    for entry in &audit {
        assert_eq!(entry.actor, actor);
        let detail = entry.detail.as_deref().unwrap();
        assert!(detail.ends_with("(automatic: on divergence local_wins)"), "{detail}");
        assert!(detail.starts_with(&format!("{}: remote ", w.mirror_id)), "{detail}");
    }
    assert_eq!(
        restore_points(w.ctx.backend().as_ref(), &w.ctx.cipher, &w.repo.uid)
            .await
            .unwrap()
            .len(),
        2
    );

    for ref_name in [branch("feature"), tag("v1")] {
        let record = w.record(&ref_name).await;
        w.restore(&record).await;
    }
    assert_eq!(w.remote(&branch("feature")).await, Some(forge_feature));
    assert_eq!(w.remote(&tag("v1")).await, Some(forge_tag));

    let again = w.sync().await;
    assert_eq!(again.resolved, Vec::<String>::new());
    assert_eq!(
        sorted(again.diverged.clone()),
        [branch("feature"), tag("one-side"), tag("v1")]
    );
    assert!(w.records().await.iter().all(|r| r.status == ForcedStatus::Restored));
    assert_eq!(w.audited().await.len(), 2);
}

#[tokio::test]
async fn an_archived_repo_has_neither_side_overwritten_by_a_level() {
    for level in [OnDiverge::LocalWins, OnDiverge::RemoteWins] {
        let w = World::new(|m| m.on_diverge.branches = level).await;
        let local = w.local_branch("feature", &date(10)).await;
        let forge = w.forge_branch("feature", &date(20)).await;
        gitquarry_test_support::set_archived(&w.ctx, &w.repo, true).await;

        let report = w.sync().await;

        assert_eq!(report.resolved, Vec::<String>::new(), "{level:?}");
        assert_eq!(report.errors, [], "{level:?}");
        assert_eq!(report.diverged, [branch("feature")], "{level:?}");
        assert_eq!(w.local(&branch("feature")).await, Some(local), "{level:?}");
        assert_eq!(w.remote(&branch("feature")).await, Some(forge), "{level:?}");
        assert!(w.records().await.is_empty(), "{level:?}");
    }
}

/// `RemoteWins` on "sync now" (the `Manual` trigger) writes the forge's
/// branch and tag here through the manifest, and the overwritten local shas
/// are restorable.
#[tokio::test]
async fn remote_wins_overwrites_this_repo_recoverably_on_sync_now() {
    let w = World::new(|m| {
        m.on_diverge.branches = OnDiverge::RemoteWins;
        m.on_diverge.tags = OnDiverge::RemoteWins;
    })
    .await;
    let local_feature = w.local_branch("feature", &date(20)).await;
    let forge_feature = w.forge_branch("feature", &date(10)).await;
    let local_tag = w.local_tag("v1", &date(20)).await;
    let forge_tag = w.forge_tag("v1", &date(10)).await;

    let report = w.sync_as(SyncTrigger::Manual).await;

    assert_eq!(sorted(report.resolved.clone()), [branch("feature"), tag("v1")]);
    assert_eq!(report.failure_summary(), None);
    assert_eq!(w.local(&branch("feature")).await, Some(forge_feature.clone()));
    assert_eq!(w.local(&tag("v1")).await, Some(forge_tag.clone()));
    let served = w.ctx.open_mirror(&w.repo).await.unwrap();
    assert_eq!(
        git(&served.path, &["rev-parse", &branch("feature")]).await,
        forge_feature
    );
    drop(served);
    for (ref_name, overwritten) in [(branch("feature"), &local_feature), (tag("v1"), &local_tag)] {
        let record = w.record(&ref_name).await;
        assert_eq!(record.side, Side::Local);
        assert_eq!(&record.overwritten_sha, overwritten);
        assert_eq!(record.policy, Some(OnDiverge::RemoteWins));
        w.restore(&record).await;
        assert_eq!(w.local(&ref_name).await.as_ref(), Some(overwritten), "{ref_name}");
    }
    let details: Vec<String> = w.audited().await.into_iter().filter_map(|e| e.detail).collect();
    assert_eq!(details.len(), 2);
    assert!(
        details
            .iter()
            .all(|d| d.contains(": local ") && d.ends_with("remote_wins)"))
    );
}

/// `NewestWins` keeps the side whose committer (branch) or tagger (annotated
/// tag) date is later, in either direction; equal dates and a date in the
/// future decide nothing.
#[tokio::test]
async fn newest_wins_keeps_the_later_side_and_leaves_ties_and_future_dates() {
    let w = World::new(|m| {
        m.on_diverge.branches = OnDiverge::NewestWins;
        m.on_diverge.tags = OnDiverge::NewestWins;
    })
    .await;
    let newer_here = w.local_branch("newer-here", &date(20)).await;
    w.forge_branch("newer-here", &date(10)).await;
    w.local_branch("newer-there", &date(10)).await;
    let newer_there = w.forge_branch("newer-there", &date(20)).await;
    let tie_here = w.local_branch("tie", &date(10)).await;
    let tie_there = w.forge_branch("tie", &date(10)).await;
    let future = format!(
        "{} +0000",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 24 * 60 * 60
    );
    let future_here = w.local_branch("future", &future).await;
    let future_there = w.forge_branch("future", &date(10)).await;
    w.local_tag("v1", &date(10)).await;
    let tag_there = w.forge_tag("v1", &date(20)).await;

    let report = w.sync().await;

    assert_eq!(
        sorted(report.resolved.clone()),
        [branch("newer-here"), branch("newer-there"), tag("v1")]
    );
    assert_eq!(sorted(report.diverged.clone()), [branch("future"), branch("tie")]);
    assert_eq!(w.remote(&branch("newer-here")).await, Some(newer_here));
    assert_eq!(w.local(&branch("newer-there")).await, Some(newer_there));
    assert_eq!(w.local(&tag("v1")).await, Some(tag_there));
    for (name, here, there) in [("tie", tie_here, tie_there), ("future", future_here, future_there)] {
        assert_eq!(w.local(&branch(name)).await, Some(here), "{name}");
        assert_eq!(w.remote(&branch(name)).await, Some(there), "{name}");
        assert_eq!(w.state(&branch(name)).await, (Some(RefSyncStatus::Diverged), None));
    }
    assert_eq!(w.records().await.len(), 3);
    assert!(
        w.records()
            .await
            .iter()
            .all(|r| r.policy == Some(OnDiverge::NewestWins))
    );
}

/// The default level touches nothing: both refs reported diverged with the
/// reasons they always had, no record, no audit.
#[tokio::test]
async fn manual_changes_nothing() {
    let w = World::new(|_| {}).await;
    let here = w.local_branch("feature", &date(20)).await;
    let there = w.forge_branch("feature", &date(10)).await;
    let tag_here = w.local_tag("v1", &date(20)).await;
    let tag_there = w.forge_tag("v1", &date(10)).await;

    let report = w.sync().await;

    assert_eq!(report.resolved, Vec::<String>::new());
    assert_eq!(sorted(report.diverged.clone()), [branch("feature"), tag("v1")]);
    assert_eq!(w.local(&branch("feature")).await, Some(here));
    assert_eq!(w.remote(&branch("feature")).await, Some(there));
    assert_eq!(w.local(&tag("v1")).await, Some(tag_here));
    assert_eq!(w.remote(&tag("v1")).await, Some(tag_there));
    assert_eq!(w.state(&branch("feature")).await, (Some(RefSyncStatus::Diverged), None));
    assert_eq!(
        w.state(&tag("v1")).await,
        (Some(RefSyncStatus::Diverged), Some(RefStatusReason::TagMoved))
    );
    assert!(w.records().await.is_empty());
    assert!(w.audited().await.is_empty());
}

/// A protected branch, a protected tag and the branch `HEAD` points at stay
/// diverged under every automatic level, marked `Protected`.
#[tokio::test]
async fn protected_refs_and_head_are_never_resolved() {
    for level in [OnDiverge::LocalWins, OnDiverge::RemoteWins, OnDiverge::NewestWins] {
        let w = World::new(|m| {
            m.on_diverge.branches = level;
            m.on_diverge.tags = level;
        })
        .await;
        w.protect(Some("stable"), Some("v1")).await;
        let mut expected = Vec::new();
        for name in ["main", "stable"] {
            let here = w.local_branch(name, &date(20)).await;
            let there = w.forge_branch(name, &date(10)).await;
            expected.push((branch(name), here, there));
        }
        let here = w.local_tag("v1", &date(20)).await;
        let there = w.forge_tag("v1", &date(10)).await;
        expected.push((tag("v1"), here, there));

        let report = w.sync().await;

        assert_eq!(report.resolved, Vec::<String>::new(), "{level:?}");
        for (ref_name, here, there) in expected {
            assert_eq!(w.local(&ref_name).await, Some(here), "{level:?} {ref_name}");
            assert_eq!(w.remote(&ref_name).await, Some(there), "{level:?} {ref_name}");
            assert_eq!(
                w.state(&ref_name).await,
                (Some(RefSyncStatus::Diverged), Some(RefStatusReason::Protected)),
                "{level:?} {ref_name}"
            );
        }
        assert!(w.records().await.is_empty(), "{level:?}");
    }
}

#[tokio::test]
async fn a_restore_another_process_has_just_made_is_not_overwritten_again() {
    let w = World::new(|m| m.on_diverge.branches = OnDiverge::LocalWins).await;
    let feature = branch("feature");
    w.local_branch("feature", &date(10)).await;
    let there = w.forge_branch("feature", &date(20)).await;
    assert_eq!(w.sync().await.resolved, [feature.as_str()]);
    let (server, repo) = w.server().await;
    w.restore(&w.record(&feature).await).await;
    // A second force within the same second is refused for its record's name.
    tokio::time::sleep(Duration::from_millis(1100)).await;

    let report = sync_mirror_once(&server, &repo, &w.mirror().await, SyncTrigger::Sweep)
        .await
        .unwrap();

    assert_eq!(report.resolved, Vec::<String>::new());
    assert_eq!(report.diverged, [feature.as_str()]);
    assert_eq!(w.remote(&feature).await, Some(there));
}

#[tokio::test]
async fn a_branch_another_process_has_just_protected_or_made_default_is_not_resolved() {
    let w = World::new(|m| m.on_diverge.branches = OnDiverge::LocalWins).await;
    let mut there = Vec::new();
    for name in ["stable", "trunk"] {
        w.local_branch(name, &date(20)).await;
        there.push(w.forge_branch(name, &date(10)).await);
    }
    let (server, repo) = w.server().await;
    w.protect(Some("stable"), None).await;
    let (mut manifest, etag) = w.repo.remote.get_manifest().await.unwrap();
    manifest.head = Some(branch("trunk"));
    let _ = w.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();

    let report = sync_mirror_once(&server, &repo, &w.mirror().await, SyncTrigger::Sweep)
        .await
        .unwrap();

    assert_eq!(report.resolved, Vec::<String>::new());
    for (name, there) in ["stable", "trunk"].into_iter().zip(there) {
        assert_eq!(w.remote(&branch(name)).await, Some(there), "{name}");
        assert_eq!(
            w.state(&branch(name)).await,
            (Some(RefSyncStatus::Diverged), Some(RefStatusReason::Protected)),
            "{name}"
        );
    }
}

/// The pre-serve sync only reports a divergence, whatever the level; the
/// next sweep resolves it.
#[tokio::test]
async fn the_pre_serve_sync_never_resolves() {
    let w = World::new(|m| m.on_diverge.branches = OnDiverge::LocalWins).await;
    let here = w.local_branch("feature", &date(10)).await;
    let there = w.forge_branch("feature", &date(20)).await;

    let report = w.sync_as(SyncTrigger::PreServe).await;

    assert_eq!(report.diverged, [branch("feature")]);
    assert_eq!(report.resolved, Vec::<String>::new());
    assert_eq!(w.remote(&branch("feature")).await, Some(there));
    assert!(w.records().await.is_empty());
    assert_eq!(w.state(&branch("feature")).await, (Some(RefSyncStatus::Diverged), None));

    assert_eq!(w.sync().await.resolved, [branch("feature")]);
    assert_eq!(w.remote(&branch("feature")).await, Some(here));
}

/// Past `MAX_FORCES_PER_WINDOW` forces of the mirror in the window, the rest
/// stay diverged, nothing of theirs is written, and the run says why.
#[tokio::test]
async fn the_force_cap_holds_back_the_rest() {
    let w = World::new(|m| m.on_diverge.branches = OnDiverge::LocalWins).await;
    let names: Vec<String> = (0..=MAX_FORCES_PER_WINDOW).map(|i| format!("b{i:02}")).collect();
    for name in &names {
        w.local_branch(name, &date(10)).await;
        w.forge_branch(name, &date(20)).await;
    }
    let last = branch(names.last().unwrap());
    let there = w.remote(&last).await;

    let report = w.sync().await;

    assert_eq!(report.resolved.len(), MAX_FORCES_PER_WINDOW);
    assert_eq!(report.resolutions_capped, std::slice::from_ref(&last));
    assert_eq!(report.diverged, std::slice::from_ref(&last));
    assert!(
        report.failure_summary().unwrap().contains("held back"),
        "{:?}",
        report.failure_summary()
    );
    assert_eq!(w.remote(&last).await, there);
    assert_eq!(w.state(&last).await, (Some(RefSyncStatus::Diverged), None));
    assert_eq!(w.records().await.len(), MAX_FORCES_PER_WINDOW);
}
