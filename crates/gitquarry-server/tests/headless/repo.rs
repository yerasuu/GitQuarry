//! `gitquarry repo`: creating a repo, and its settings tab, by command.

use crate::instance::Instance;
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Cas, settings};
use gitquarry_test_support::{Work, git};
use std::collections::BTreeMap;

/// An initialised instance with the account `alice`.
async fn with_alice(dir: &std::path::Path) -> Instance {
    let instance = Instance::new(dir, "");
    instance.ok(&["init"], "");
    gitquarry_test_support::user(&instance.ctx().await, "alice", false).await;
    instance
}

/// `show` as setting and value, the lines of a value joined again.
fn shown(instance: &Instance, repo: &str) -> BTreeMap<String, String> {
    let text = instance.ok(&["repo", "show", repo], "").replace("\n\t", "\u{1f}");
    text.lines()
        .map(|line| line.split_once('\t').unwrap())
        .map(|(name, value)| (name.to_string(), value.replace('\u{1f}', "\n")))
        .collect()
}

async fn audited(instance: &Instance) -> Vec<(String, String, Option<String>)> {
    let ctx = instance.ctx().await;
    let mut entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    entries.reverse();
    entries
        .into_iter()
        .filter(|entry| entry.actor == "operator" && entry.action.starts_with("repo."))
        .map(|entry| (entry.action, entry.target, entry.detail))
        .collect()
}

#[tokio::test]
async fn a_repo_is_created_empty_or_from_a_template() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_alice(dir.path()).await;
    let error = instance.refused(&["repo", "create", "nobody/proj"], "");
    assert!(error.contains("no account or group is called 'nobody'"), "{error}");
    instance.ok(&["repo", "create", "alice/base", "--description", "A base"], "");
    let error = instance.refused(&["repo", "create", "alice/base"], "");
    assert!(error.contains("already called 'alice/base'"), "{error}");
    assert_eq!(shown(&instance, "alice/base")["visibility"], "private");

    let ctx = instance.ctx().await;
    let base = ctx.resolve_repo("alice/base").await.unwrap().unwrap();
    let work = Work::new().await;
    work.commit(&[("README", "hello\n")], "first").await;
    work.push(&base, "refs/heads/main").await;
    let from = ["repo", "create", "alice/new", "--template", "alice/base"];
    let error = instance.refused(&from, "");
    assert!(error.contains("template"), "{error}");
    instance.ok(&["repo", "set", "alice/base", "template", "on"], "");
    let error = instance.refused(&[from.as_slice(), &["--visibility", "public"]].concat(), "");
    assert!(error.contains("takes its description and visibility"), "{error}");
    instance.ok(&from, "");
    let new = shown(&instance, "alice/new");
    assert_eq!(new["description"], "A base");
    assert_eq!(new["default-branch"], "main");
    assert_eq!(new["template"], "off");
}

#[tokio::test]
async fn every_setting_is_changed_alone_shown_and_audited() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_alice(dir.path()).await;
    instance.ok(&["repo", "create", "alice/proj"], "");
    let ctx = instance.ctx().await;
    let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let work = Work::new().await;
    work.commit(&[("README", "hello\n")], "first").await;
    git(work.path(), &["branch", "next"]).await;
    git(work.path(), &["tag", "v1"]).await;
    work.push(&repo, "refs/heads/main").await;

    let mut expected = shown(&instance, "alice/proj");
    let states = format!("{}\nwaiting | Waiting", expected["workflow-states"]);
    let priorities = format!("{}\nsomeday | Someday", expected["issue-priorities"]);
    let kinds = format!("{}\nspike | Spike", expected["issue-kinds"]);
    let settings = [
        ("description", "What it is", "repo.set_conf"),
        ("visibility", "public", "repo.set_conf"),
        ("template", "on", "repo.set_conf"),
        ("default-branch", "next", "repo.set_default_branch"),
        ("protected-branches", "main,next", "repo.set_protected_branches"),
        ("protected-tags", "v1", "repo.set_protected_tags"),
        ("signed-branches", "main", "repo.set_require_signed_commits"),
        ("required-reviewers", "alice", "repo.set_required_reviewers"),
        ("topics", "git,rust", "repo.set_topics"),
        ("labels", "bug:#d73a4a", "repo.set_labels"),
        ("close-issues-on", "any_branch", "repo.set_close_issues_on"),
        ("lfs-max-blob-size", "100M", "repo.set_lfs_max_blob_size"),
        ("workflow-states", states.as_str(), "repo.set_workflow_states"),
        ("issue-priorities", priorities.as_str(), "repo.set_issue_priorities"),
        ("issue-kinds", kinds.as_str(), "repo.set_issue_kinds"),
        // Last: an archived repo takes no other change.
        ("archived", "on", "repo.set_conf"),
    ];
    for (setting, value, _) in settings {
        instance.ok(&["repo", "set", "alice/proj", setting, value], "");
        expected.insert(setting.to_string(), value.to_string());
        assert_eq!(shown(&instance, "alice/proj"), expected, "{setting}");
    }
    let entries = audited(&instance).await;
    let actions: Vec<_> = entries.iter().skip(1).map(|(action, _, _)| action.as_str()).collect();
    assert_eq!(actions, settings.map(|(_, _, action)| action));
    assert!(entries.iter().all(|(_, target, _)| target == "alice/proj"));
}

/// The default branch is part of what is archived; the settings are not.
#[tokio::test]
async fn an_archived_repo_keeps_its_default_branch_until_it_is_unarchived() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_alice(dir.path()).await;
    instance.ok(&["repo", "create", "alice/proj"], "");
    let ctx = instance.ctx().await;
    let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let work = Work::new().await;
    work.commit(&[("README", "hello\n")], "first").await;
    git(work.path(), &["branch", "next"]).await;
    work.push(&repo, "refs/heads/main").await;
    let set = |setting, value| ["repo", "set", "alice/proj", setting, value];
    instance.ok(&set("archived", "on"), "");

    let error = instance.refused(&set("default-branch", "next"), "");
    assert!(error.contains("archived and read-only"), "{error}");
    assert_eq!(shown(&instance, "alice/proj")["default-branch"], "main");
    instance.ok(&set("description", "Kept for reference"), "");

    instance.ok(&set("archived", "off"), "");
    instance.ok(&set("default-branch", "next"), "");
    assert_eq!(shown(&instance, "alice/proj")["default-branch"], "next");
}

#[tokio::test]
async fn a_setting_the_tab_would_refuse_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_alice(dir.path()).await;
    instance.ok(&["repo", "create", "alice/proj"], "");
    let before = shown(&instance, "alice/proj");
    let long = "x".repeat(10_000);
    let one_state = before["workflow-states"].lines().next().unwrap();
    for (setting, value) in [
        ("description", long.as_str()),
        ("visibility", "secret"),
        ("archived", "yes"),
        ("default-branch", "missing"),
        ("required-reviewers", "nobody"),
        ("labels", "bug"),
        ("close-issues-on", "never"),
        ("lfs-max-blob-size", "big"),
        // No tracker to ask which are used, so none may go.
        ("workflow-states", one_state),
        ("colour", "blue"),
    ] {
        let error = instance.refused(&["repo", "set", "alice/proj", setting, value], "");
        assert!(!error.is_empty(), "{setting}");
        assert_eq!(shown(&instance, "alice/proj"), before, "{setting}");
    }
    assert_eq!(audited(&instance).await.len(), 1, "only the creation");
    let error = instance.refused(&["repo", "set", "alice/other", "topics", "x"], "");
    assert!(error.contains("alice/other"), "{error}");
}

#[tokio::test]
async fn permissions_are_granted_and_a_repo_is_moved() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_alice(dir.path()).await;
    gitquarry_test_support::user(&instance.ctx().await, "bob", false).await;
    instance.ok(&["repo", "create", "alice/proj"], "");
    let list = || instance.ok(&["repo", "permission", "list", "alice/proj"], "");
    let before = list();
    let set = |user: &str, tier: &str| instance.run(&["repo", "permission", "set", "alice/proj", user, tier], "");
    assert!(set("bob", "developer").status.success());
    assert!(list().contains("bob\tdeveloper\n"), "{}", list());
    assert!(!set("bob", "everything").status.success());
    assert!(!set("nobody", "reporter").status.success());
    assert!(set("bob", "none").status.success());
    assert_eq!(list(), before);

    let error = instance.refused(&["repo", "move", "alice/proj", "alice/proj"], "");
    assert!(error.contains("already has that name"), "{error}");
    let error = instance.refused(&["repo", "move", "alice/proj", "nobody/proj"], "");
    assert!(error.contains("no account or group"), "{error}");
    instance.ok(&["repo", "move", "alice/proj", "bob/tool"], "");
    assert_eq!(shown(&instance, "bob/tool")["name"], "bob/tool");
    let entries = audited(&instance).await;
    let (action, target, detail) = entries.last().unwrap();
    assert_eq!((action.as_str(), target.as_str()), ("repo.move", "alice/proj"));
    assert_eq!(detail.as_deref(), Some("bob/tool"));
}

/// What an operator does with a repo that nothing tells whose it is.
#[tokio::test]
async fn a_repo_is_given_to_whoever_has_its_namespace_only_when_told_to() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_alice(dir.path()).await;
    instance.ok(&["repo", "create", "alice/proj"], "");
    let ctx = instance.ctx().await;
    let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let (config, etag) = repo.remote.get_repo_config().await.unwrap();
    let alice = config.owner.clone();
    let deleted = Some(OwnerRef::User(Uid::new()));
    let left = RepoConfig {
        owner: deleted.clone(),
        ..config
    };
    let stored = settings::put_repo_config(
        ctx.backend.as_ref(),
        repo.uid.as_str(),
        &left,
        etag.as_deref(),
        &ctx.cipher,
    );
    assert_eq!(stored.await.unwrap(), Cas::Ok);
    let owner = async || {
        let remote = instance.ctx().await.remote_for_uid(&repo.uid);
        remote.get_repo_config().await.unwrap().0.owner
    };

    instance.ok(&["repo", "create", "alice/hers"], "");
    instance.ok(&["repo", "set", "alice/proj", "description", "edited"], "");
    instance.ok(&["repo", "move", "alice/proj", "alice/tool"], "");
    assert_eq!(owner().await, deleted);
    let listed = instance.ok(&["repos", "list", "--no-owner"], "");
    assert!(listed.contains("\talice/tool\tuser:"), "{listed}");
    assert!(!listed.contains("alice/hers"), "{listed}");

    instance.ok(&["repo", "move", "alice/tool", "alice/tool"], "");
    assert_eq!(owner().await, alice);
    let listed = instance.ok(&["repos", "list", "--no-owner"], "");
    assert!(!listed.contains("alice/"), "{listed}");
    let entries = audited(&instance).await;
    let (action, target, detail) = entries.last().unwrap();
    assert_eq!((action.as_str(), target.as_str()), ("repo.set_owner", "alice/tool"));
    assert_eq!(detail.as_deref(), Some("alice"));
    let error = instance.refused(&["repo", "move", "alice/tool", "alice/tool"], "");
    assert!(error.contains("already has that name"), "{error}");
}

#[tokio::test]
async fn a_permission_list_that_lacks_an_unreadable_account_fails() {
    let dir = tempfile::tempdir().unwrap();
    let instance = with_alice(dir.path()).await;
    gitquarry_test_support::user(&instance.ctx().await, "bob", false).await;
    instance.ok(&["repo", "create", "alice/proj"], "");
    instance.ok(&["repo", "permission", "set", "alice/proj", "bob", "developer"], "");
    let ctx = instance.ctx().await;
    let key = ".conf/users/bob.json";
    let not_a_user = ctx
        .cipher
        .seal(key, b"not a record", CompressionStrategy::None)
        .unwrap();

    for (stored, why) in [
        (not_a_user, "the list is incomplete: 1 account(s)"),
        // A wrong key or corruption, which no list is given for.
        (b"garbage".to_vec(), "couldn't read the record of user "),
    ] {
        let (_, etag) = ctx.backend.get(key).await.unwrap();
        let _ = ctx.backend.put_cas(key, stored, etag.as_deref()).await.unwrap();

        let out = instance.run(&["repo", "permission", "list", "alice/proj"], "");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{error}");
        assert!(error.contains(why), "{error}");
    }
}
