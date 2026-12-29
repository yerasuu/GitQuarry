//! `gitquarry mirror list|show|add|edit|sync|delete`, against a fake forge.

use crate::instance::Instance;
use gitquarry_core::storage::audit;
use gitquarry_mirror_external::domain;
use gitquarry_test_support::fake_github::FakeGitHub;
use gitquarry_test_support::{Work, git};
use std::collections::BTreeMap;

const REPO: [&str; 2] = ["--repo", "alice/proj"];

/// A repo with one commit on `main`, in an instance that allows mirrors on
/// loopback.
async fn with_repo(dir: &std::path::Path) -> (Instance, Work) {
    let instance = Instance::new(dir, "");
    instance.ok(&["init"], "");
    instance.ok(&["settings", "external-mirrors", "--hosts", "http://127.0.0.1"], "");
    let repo = gitquarry_test_support::repo(&instance.ctx().await, "alice/proj").await;
    let work = Work::new().await;
    work.commit(&[("f.txt", "one\n")], "one").await;
    work.push(&repo, "refs/heads/main").await;
    (instance, work)
}

fn args<'a>(command: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    [&["mirror", command], REPO.as_slice(), rest].concat()
}

fn shown(instance: &Instance, id: &str) -> BTreeMap<String, String> {
    let text = instance.ok(&args("show", &["--mirror", id]), "");
    text.lines()
        .map(|line| line.split_once('\t').unwrap())
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mirror_is_added_edited_synced_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (instance, work) = with_repo(dir.path()).await;
    let fake = FakeGitHub::start("acme", "demo").await;
    let url = fake.repo_url("acme", "demo");
    let add = |rest: &[&'static str]| [args("add", &["--url", &url]).as_slice(), rest].concat();

    let error = instance.refused(&add(&["--direction", "sideways"]), &fake.token);
    assert!(error.contains("push_only, pull_only, bidirectional"), "{error}");
    let error = instance.refused(
        &add(&["--on-diverge-tags", "remote_wins", "--direction", "push_only"]),
        "t",
    );
    assert!(error.contains("needs a direction that pulls"), "{error}");
    let error = instance.refused(&args("add", &["--url", "https://elsewhere.example/a/b.git"]), "t");
    assert!(error.contains("elsewhere.example"), "{error}");
    let error = instance.refused(&add(&["s3cret"]), "");
    assert!(!error.contains("s3cret"), "{error}");

    let settings = [
        "--direction",
        "push_only",
        "--label",
        "public copy",
        "--branches",
        "main",
    ];
    let id = instance.ok(&add(&settings), &format!("{}\n", fake.token));
    let id = id.trim();
    let before = shown(&instance, id);
    assert_eq!(before["url"], url);
    assert_eq!(before["token"], "set");
    assert_eq!(before["enabled"], "on");
    assert!(!instance.ok(&args("list", &[]), "").contains(&fake.token));

    let edit = |rest: &[&'static str]| [args("edit", &["--mirror", id]).as_slice(), rest].concat();
    instance.refused(&edit(&[]), "");
    let error = instance.refused(&edit(&["--max-deletions", "many"]), "");
    assert!(error.contains("not a number"), "{error}");
    let moved = format!("http://127.0.0.1:1/{}", "acme/demo.git");
    let error = instance.refused(&args("edit", &["--mirror", id, "--url", &moved]), "");
    assert!(error.contains("token"), "{error}");
    instance.ok(&edit(&["--max-deletions", "5", "--priority", "9"]), "");
    let mut expected = before;
    expected.insert("max-deletions".to_string(), "5".to_string());
    expected.insert("priority".to_string(), "9".to_string());
    assert_eq!(shown(&instance, id), expected);

    instance.ok(&["repo", "set", "alice/proj", "archived", "on"], "");
    let error = instance.refused(&args("sync", &["--mirror", id]), "");
    assert!(error.contains("archived"), "{error}");
    assert_eq!(shown(&instance, id)["last-notice"], "archived");
    assert_eq!(git(&fake.git_dir, &["for-each-ref"]).await, "");
    instance.ok(&["repo", "set", "alice/proj", "archived", "off"], "");

    instance.ok(&args("sync", &["--mirror", id]), "");
    let head = git(work.path(), &["rev-parse", "HEAD"]).await;
    assert_eq!(git(&fake.git_dir, &["rev-parse", "refs/heads/main"]).await, head);
    assert_eq!(shown(&instance, id)["refs/heads/main"], "in sync");

    instance.ok(&edit(&["--new-token"]), "next-token\n");
    let ctx = instance.ctx().await;
    let uid = ctx.resolve_repo("alice/proj").await.unwrap().unwrap().uid;
    let (stored, _etag) = domain::get(&ctx, &uid, id).await.unwrap().unwrap();
    assert_eq!(stored.token.expose(), "next-token");
    instance.ok(&["settings", "external-mirrors", "--hosts", ""], "");
    let error = instance.refused(&args("sync", &["--mirror", id]), "");
    assert!(error.contains("127.0.0.1") && !error.contains("next-token"), "{error}");
    assert_ne!(shown(&instance, id)["last-error"], "-");
    assert_eq!(shown(&instance, id)["last-notice"], "-");

    instance.ok(&args("delete", &["--mirror", id]), "");
    assert_eq!(instance.ok(&args("list", &[]), "").lines().count(), 1);
    let error = instance.refused(&args("delete", &["--mirror", id]), "");
    assert!(error.contains("no external mirror"), "{error}");

    let mut entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    entries.reverse();
    let audited: Vec<_> = entries
        .iter()
        .filter(|entry| entry.action.starts_with("mirror.") && entry.target == "alice/proj")
        .map(|entry| entry.action.as_str())
        .collect();
    let expected = [
        "mirror.add",
        "mirror.edit",
        "mirror.sync",
        "mirror.edit",
        "mirror.delete",
    ];
    assert_eq!(audited, expected);
    let last = entries.last().unwrap().detail.as_deref().unwrap();
    assert!(last.starts_with(&format!("public copy ({id}): purged")), "{last}");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_force_overwrote_is_listed_and_put_back() {
    let dir = tempfile::tempdir().unwrap();
    let (instance, work) = with_repo(dir.path()).await;
    let fake = FakeGitHub::start("acme", "demo").await;
    let url = fake.repo_url("acme", "demo");
    let id = instance.ok(&args("add", &["--url", &url]), &fake.token);
    let id = id.trim();
    let ours = git(work.path(), &["rev-parse", "HEAD"]).await;
    git(work.path(), &["checkout", "-q", "--orphan", "theirs"]).await;
    let theirs = work.commit(&[("f.txt", "two\n")], "two").await;
    let forge = fake.git_dir.to_string_lossy();
    git(work.path(), &["push", "-q", &forge, "theirs:refs/heads/main"]).await;

    let main = ["--mirror", id, "--ref", "refs/heads/main"];
    let force = [
        "--direction",
        "remote",
        "--apply",
        "--confirm-ref",
        "refs/heads/main",
        "--confirm-head",
    ];
    instance.ok(&args("force", &[main.as_slice(), &force].concat()), "");
    assert_eq!(git(&fake.git_dir, &["rev-parse", "refs/heads/main"]).await, ours);
    let list = instance.ok(&args("forced", &["--mirror", id]), "");
    let row: Vec<_> = list.lines().nth(1).unwrap().split('\t').collect();
    assert_eq!(row[..4], ["refs/heads/main", "remote", theirs.as_str(), ours.as_str()]);
    assert_eq!(row[6], "restorable");

    let error = instance.refused(
        &args("restore-forced", &[main.as_slice(), &["--side", "remote"]].concat()),
        "",
    );
    assert!(error.contains("--sha is required"), "{error}");
    let restore = args(
        "restore-forced",
        &[main.as_slice(), &["--side", "remote", "--sha", &theirs]].concat(),
    );
    instance.ok(&["repo", "set", "alice/proj", "archived", "on"], "");
    let error = instance.refused(&restore, "");
    assert!(error.contains("unarchive it first"), "{error}");
    assert_eq!(git(&fake.git_dir, &["rev-parse", "refs/heads/main"]).await, ours);
    instance.ok(&["repo", "set", "alice/proj", "archived", "off"], "");
    instance.ok(&restore, "");
    assert_eq!(git(&fake.git_dir, &["rev-parse", "refs/heads/main"]).await, theirs);
    let list = instance.ok(&args("forced", &["--mirror", id]), "");
    assert!(list.ends_with("\trestored\n"), "{list}");
}

/// The older subcommands stay where they were.
#[tokio::test]
async fn the_deletion_queue_is_still_under_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let (instance, _work) = with_repo(dir.path()).await;
    instance.ok(&args("deletions", &[]), "");
    let help = instance.ok(&["mirror", "--help"], "");
    assert!(help.contains("mirror add") && help.contains("mirror restore"), "{help}");
}
