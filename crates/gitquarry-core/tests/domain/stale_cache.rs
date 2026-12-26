//! What the server decides right after a push. The push's hook stores the refs
//! from a process of its own, as another instance on the bucket does, so for a
//! while the server's read cache still answers with those from before.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::merge_request::{
    self, MergeOutcome, MergePreview, NewMergeRequest, Rejection, RejectionKind, StateChange, conflicts,
    fast_forwardable, merge, preview_merge,
};
use gitquarry_core::domain::release::{self, TagPlan};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_core::storage::merge_requests::{MergeRequestMeta, MergeStrategy};
use gitquarry_core::storage::settings::put_repo_config;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Work, ctx, git};
use std::sync::Arc;

const HEAD: &str = "refs/heads/main";

struct World {
    _dir: tempfile::TempDir,
    /// Writes to the bucket behind the server's back.
    hook: AppContext,
    pushed: ResolvedRepo,
    server: AppContext,
    target: ResolvedRepo,
    work: Work,
}

/// `team/proj` with `feature` one commit ahead of `main`, already read by the
/// server, whose cache keeps it from then on.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let hook = ctx(&dir.path().join("hook"));
    let pushed = repo::create(&hook, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("f.txt", "base\n")], "base").await;
    git(work.path(), &["checkout", "-q", "-b", "feature"]).await;
    work.commit(&[("f.txt", "feature\n")], "feature").await;
    work.push(&pushed, HEAD).await;
    let server = AppContext {
        backend: Arc::new(s3db::CachedBackend::new(hook.backend(), s3db::CacheConfig::default())),
        cipher: Arc::clone(&hook.cipher),
        ..ctx(&dir.path().join("server"))
    };
    let target = ResolvedRepo {
        uid: pushed.uid.clone(),
        remote: server.remote_for_uid(&pushed.uid),
    };
    server.open_mirror(&target).await.unwrap();
    World {
        _dir: dir,
        hook,
        pushed,
        server,
        target,
        work,
    }
}

impl World {
    /// Opens a merge request behind the server's back.
    async fn open(&self, source: &ResolvedRepo, source_branch: &str, target_branch: &str) -> MergeRequestMeta {
        let new = NewMergeRequest {
            source_repo: &source.uid,
            source_branch,
            target_branch,
            title: "t",
            description: "d",
            author: "alice",
        };
        merge_request::create(&self.hook, &self.pushed, new, Locale::En)
            .await
            .unwrap()
    }

    async fn push(&self) {
        self.work.push(&self.pushed, HEAD).await;
    }

    /// Changes the repo's settings behind the server's back, once its cache has
    /// the ones from before.
    async fn change_config(&self, change: impl FnOnce(&mut RepoConfig)) {
        self.target.remote.get_repo_config().await.unwrap();
        let (mut config, etag) = self.pushed.remote.get_repo_config().await.unwrap();
        change(&mut config);
        let (backend, uid) = (self.hook.backend(), self.pushed.uid.as_str());
        let cas = put_repo_config(backend.as_ref(), uid, &config, etag.as_deref(), &self.hook.cipher).await;
        assert_eq!(cas.unwrap(), Cas::Ok);
    }

    /// A push through the server itself: git moves its mirror's refs.
    async fn push_through_the_server(&self) {
        self.push().await;
        let mirror = self.server.mirrors_root.join(self.target.uid.as_str());
        let work = self.work.git_dir();
        git(
            &mirror,
            &["fetch", "-q", work.to_str().unwrap(), "+refs/heads/*:refs/heads/*"],
        )
        .await;
    }

    async fn stored(&self, name: &str) -> Option<String> {
        let (manifest, _) = self.pushed.remote.get_manifest().await.unwrap();
        manifest.refs.get(name).cloned()
    }

    /// Whether `merged` is what `branch` points at, with `tip` in it.
    async fn landed(&self, branch: &str, merged: &str, tip: &str) -> bool {
        let mirror = self.hook.open_mirror(&self.pushed).await.unwrap();
        self.stored(&format!("refs/heads/{branch}")).await.as_deref() == Some(merged)
            && gitquarry_core::git::is_ancestor(&mirror.path, tip, merged)
                .await
                .unwrap()
    }
}

fn merged(outcome: anyhow::Result<MergeOutcome>) -> String {
    match outcome.unwrap() {
        MergeOutcome::Merged(sha) => sha,
        MergeOutcome::Conflict(paths) => panic!("conflicts in {paths:?}"),
    }
}

#[tokio::test]
async fn a_branch_just_pushed_can_be_the_default_one() {
    let w = world().await;
    git(w.work.path(), &["branch", "late"]).await;
    w.push().await;

    let set = repo::set_default_branch(&w.target, "late", Locale::En).await.unwrap();

    assert_eq!(set, Cas::Ok);
    let (manifest, _) = w.pushed.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.head.as_deref(), Some("refs/heads/late"));
    let unknown = repo::set_default_branch(&w.target, "nope", Locale::En).await;
    assert_eq!(unknown.unwrap_err().to_string(), "'nope' isn't a branch of this repo");
}

#[tokio::test]
async fn refs_just_pushed_can_be_protected() {
    let w = world().await;
    let (server, target) = (&w.server, &w.target);

    git(w.work.path(), &["branch", "one"]).await;
    w.push().await;
    let (cas, _) = repo::set_protected_branches(server, target, "main, one", Locale::En)
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);

    git(w.work.path(), &["branch", "two"]).await;
    w.push().await;
    let (cas, _) = repo::set_require_signed_commits(server, target, "two", Locale::En)
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);

    git(w.work.path(), &["tag", "v1"]).await;
    w.push().await;
    let (cas, _) = repo::set_protected_tags(server, target, "v1", Locale::En)
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);

    let (config, _) = w.pushed.remote.get_repo_config().await.unwrap();
    assert!(config.protected_branches.contains("one"));
    assert!(config.require_signed_commits.contains("two"));
    assert!(config.protected_tags.contains("v1"));
    let unknown = repo::set_protected_branches(server, target, "main, nope", Locale::En).await;
    assert_eq!(unknown.unwrap_err().to_string(), "'nope' isn't a branch of this repo");
}

#[tokio::test]
async fn a_tag_just_pushed_can_get_a_release() {
    let w = world().await;
    let (server, target) = (&w.server, &w.target);

    git(w.work.path(), &["tag", "v1"]).await;
    w.push().await;
    let created = release::create(server, target, "v1", "One", "", false, false, "alice", Locale::En).await;
    assert_eq!(created.unwrap(), Cas::Ok);

    git(w.work.path(), &["tag", "v2"]).await;
    w.push().await;
    let plan = release::plan_tag(server, target, "v2", None, Locale::En).await;
    assert_eq!(plan.unwrap(), TagPlan::Existing);

    git(w.work.path(), &["tag", "v3"]).await;
    w.push().await;
    release::generate_notes(server, target, "v3", Locale::En).await.unwrap();
}

#[tokio::test]
async fn a_merge_into_a_branch_just_pushed_lands() {
    let w = world().await;
    git(w.work.path(), &["branch", "next", "main"]).await;
    w.push().await;
    let mr = w.open(&w.pushed, "feature", "next").await;
    let tip = w.stored("refs/heads/feature").await.unwrap();

    let sha = merged(merge(&w.server, &w.target, mr.number, "bob", MergeStrategy::Merge, Locale::En).await);

    assert!(w.landed("next", &sha, &tip).await);
}

/// Nothing else would tell: the target is where the cache says, so the write
/// goes through.
#[tokio::test]
async fn a_merge_lands_the_source_as_just_pushed() {
    let w = world().await;
    let mr = w.open(&w.pushed, "feature", "main").await;
    let tip = w.work.commit(&[("g.txt", "late\n")], "late").await;
    w.push().await;

    let preview = preview_merge(&w.server, &w.target, mr.number, &MergeStrategy::Merge, Locale::En).await;
    let MergePreview::Clean { head_sha, .. } = preview.unwrap() else {
        panic!("nothing conflicts");
    };
    assert_eq!(head_sha, tip);

    let tip = w.work.commit(&[("h.txt", "later\n")], "later").await;
    w.push().await;
    let sha = merged(merge(&w.server, &w.target, mr.number, "bob", MergeStrategy::Merge, Locale::En).await);
    assert!(w.landed("main", &sha, &tip).await);
}

#[tokio::test]
async fn a_merge_lands_a_forks_branch_as_just_pushed() {
    let w = world().await;
    let owner = gitquarry_core::storage::entities::OwnerRef::User(gitquarry_core::storage::uid::Uid::new());
    let fork = repo::fork(&w.hook, &w.pushed, "bob/proj", None, owner, "bob", Locale::En)
        .await
        .unwrap()
        .unwrap();
    let mr = w.open(&fork, "feature", "main").await;
    let seen = merge_request::source_head(&w.server, &w.target, &mr).await.unwrap();
    assert!(seen.is_some());
    let tip = w.work.commit(&[("g.txt", "late\n")], "late").await;
    w.work.push(&fork, HEAD).await;

    let sha = merged(merge(&w.server, &w.target, mr.number, "bob", MergeStrategy::Merge, Locale::En).await);

    assert!(w.landed("main", &sha, &tip).await);
}

#[tokio::test]
async fn a_merge_request_closed_on_another_instance_does_not_merge() {
    let w = world().await;
    let mr = w.open(&w.pushed, "feature", "main").await;
    let main = w.stored(HEAD).await;
    let seen = merge_request::get(&w.server, &w.target, mr.number).await.unwrap();
    assert!(seen.is_some());
    let _ = merge_request::change_state(
        &w.hook,
        &w.pushed,
        mr.number,
        StateChange::Close,
        Some("alice"),
        Locale::En,
    )
    .await
    .unwrap();

    let refused = merge(&w.server, &w.target, mr.number, "bob", MergeStrategy::Merge, Locale::En).await;

    let refused = refused.err().expect("it is closed");
    assert_eq!(
        Rejection::of(&refused).map(Rejection::kind),
        Some(RejectionKind::WrongStatus),
        "{refused:#}"
    );
    assert_eq!(w.stored(HEAD).await, main);
}

#[tokio::test]
async fn a_reviewer_just_required_on_another_instance_holds_the_merge_back() {
    let w = world().await;
    let mr = w.open(&w.pushed, "feature", "main").await;
    let main = w.stored(HEAD).await;
    w.change_config(|config| {
        config.required_reviewers.insert("carol".to_string());
    })
    .await;

    let strategy = MergeStrategy::Merge;
    let previewed = preview_merge(&w.server, &w.target, mr.number, &strategy, Locale::En).await;
    let merged = merge(&w.server, &w.target, mr.number, "bob", strategy, Locale::En).await;

    for refused in [previewed.err(), merged.err()] {
        let refused = refused.expect("carol hasn't approved it");
        assert_eq!(
            Rejection::of(&refused).map(Rejection::kind),
            Some(RejectionKind::Blocked),
            "{refused:#}"
        );
    }
    assert_eq!(w.stored(HEAD).await, main);
}

/// The two hints of a merge request's page, from the server's mirror.
async fn hints(w: &World, mr: &MergeRequestMeta) -> (Option<Vec<String>>, bool) {
    let mirror = w.server.open_mirror_read(&w.target).await.unwrap();
    (
        conflicts(&w.server, &w.target, &mirror.path, mr).await.unwrap(),
        fast_forwardable(&w.server, &w.target, &mirror.path, mr).await.unwrap(),
    )
}

#[tokio::test]
async fn the_hints_follow_a_push_to_the_target() {
    let w = world().await;
    let mr = w.open(&w.pushed, "feature", "main").await;
    assert_eq!(hints(&w, &mr).await, (None, true));

    git(w.work.path(), &["checkout", "-q", "main"]).await;
    w.work.commit(&[("f.txt", "clash\n")], "clash").await;
    w.push_through_the_server().await;
    assert_eq!(hints(&w, &mr).await, (Some(vec!["f.txt".to_string()]), false));

    git(w.work.path(), &["reset", "-q", "--hard", "main~1"]).await;
    w.push_through_the_server().await;
    assert_eq!(hints(&w, &mr).await, (None, true));
}

/// The target's branch is new, and neither the cache nor the mirror has it.
#[tokio::test]
async fn the_hints_find_a_target_branch_just_pushed() {
    let w = world().await;
    git(w.work.path(), &["branch", "next", "main"]).await;
    w.push_through_the_server().await;
    let mr = w.open(&w.pushed, "feature", "next").await;

    assert_eq!(hints(&w, &mr).await, (None, true));
}

#[tokio::test]
async fn the_hints_of_a_fork_follow_a_push_that_solved_the_conflict() {
    let w = world().await;
    let owner = gitquarry_core::storage::entities::OwnerRef::User(gitquarry_core::storage::uid::Uid::new());
    let fork = repo::fork(&w.hook, &w.pushed, "bob/proj", None, owner, "bob", Locale::En)
        .await
        .unwrap()
        .unwrap();
    git(w.work.path(), &["checkout", "-q", "main"]).await;
    w.work.commit(&[("f.txt", "clash\n")], "clash").await;
    w.push_through_the_server().await;
    let mr = w.open(&fork, "feature", "main").await;
    assert_eq!(hints(&w, &mr).await, (Some(vec!["f.txt".to_string()]), false));

    git(w.work.path(), &["checkout", "-q", "-B", "feature", "main"]).await;
    w.work.commit(&[("f.txt", "solved\n")], "solved").await;
    w.work.push(&fork, HEAD).await;

    assert_eq!(hints(&w, &mr).await, (None, true));
}
