//! `gitquarry publish-mirror`, against a fake forge.

use crate::instance::Instance;
use gitquarry_core::storage::audit;
use gitquarry_test_support::fake_github::FakeGitHub;
use gitquarry_test_support::{Work, git};

fn args<'a>(command: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    [&["publish-mirror", command, "--repo", "alice/proj"], rest].concat()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mirror_is_previewed_published_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    instance.ok(&["settings", "external-mirrors", "--hosts", "http://127.0.0.1"], "");
    let repo = gitquarry_test_support::repo(&instance.ctx().await, "alice/proj").await;
    let work = Work::new().await;
    let files = [
        (
            "LICENSE",
            "SPDX-License-Identifier: MIT\n\nPermission is hereby granted...\n",
        ),
        ("src/lib.rs", "pub fn f() {}\n"),
        ("deploy/prod", "customer acme pays 42\n"),
    ];
    work.commit(&files, "one").await;
    work.push(&repo, "refs/heads/main").await;
    let fake = FakeGitHub::start("acme", "demo").await;
    let url = fake.repo_url("acme", "demo");
    let token = dir.path().join("token");
    std::fs::write(&token, format!("{}\n", fake.token)).unwrap();
    let token = token.to_string_lossy();

    let add = args("add", &["--url", &url, "--token-file", &token]);
    let error = instance.refused(&[add.as_slice(), &["--publisher", "Acme"]].concat(), "");
    assert!(error.contains("NAME <EMAIL>"), "{error}");
    let error = instance.refused(&[add.as_slice(), &["--identities", "only@one.example"]].concat(), "");
    assert!(error.contains("only@one.example"), "{error}");
    let settings = ["--label", "public", "--branches", "main", "--include", "src/**"];
    let id = instance.ok(&[add.as_slice(), &settings].concat(), "");
    let id = id.trim();

    // No publisher to author the snapshot.
    let preview = instance.ok(&args("preview", &["--mirror", id]), "");
    assert!(preview.starts_with("would be blocked"), "{preview}");
    instance.refused(&args("publish", &["--mirror", id]), "");
    let edits = [
        ("--publisher", "Acme Publisher <publish@acme.example>"),
        ("--include", "src/**\nLICENSE"),
        ("--unmapped", "passthrough"),
        ("--spdx", "MIT"),
    ];
    for (setting, value) in edits {
        instance.ok(&args("edit", &["--mirror", id, setting, value]), "");
    }
    let shown = instance.ok(&args("show", &["--mirror", id]), "");
    assert!(shown.contains("include\tsrc/**\n\tLICENSE\n"), "{shown}");
    assert!(
        shown.contains("publisher\tAcme Publisher <publish@acme.example>\n"),
        "{shown}"
    );
    assert!(shown.contains("blocked") && !shown.contains(&fake.token), "{shown}");

    let preview = instance.ok(&args("preview", &["--mirror", id]), "");
    assert!(preview.starts_with("would publish"), "{preview}");
    assert!(
        preview.contains("    src/lib.rs\n") && !preview.contains("deploy/prod"),
        "{preview}"
    );
    instance.ok(&["repo", "set", "alice/proj", "archived", "on"], "");
    let error = instance.refused(&args("publish", &["--mirror", id]), "");
    assert!(error.contains("unarchive it first"), "{error}");
    assert_eq!(git(&fake.git_dir, &["for-each-ref"]).await, "");
    instance.ok(&["repo", "set", "alice/proj", "archived", "off"], "");
    let said = instance.ok(&args("publish", &["--mirror", id]), "");
    assert_eq!(said, "public published\n");
    let tree = git(&fake.git_dir, &["ls-tree", "-r", "--name-only", "refs/heads/main"]).await;
    assert_eq!(tree.trim(), "LICENSE\nsrc/lib.rs");
    let said = instance.ok(&args("publish", &["--mirror", id]), "");
    assert_eq!(said, "public had nothing new to publish\n");

    instance.ok(&args("edit", &["--mirror", id, "--bump-epoch"]), "");
    instance.ok(&args("delete", &["--mirror", id]), "");
    assert_eq!(instance.ok(&args("list", &[]), "").lines().count(), 1);
    instance.refused(&args("delete", &["--mirror", id]), "");

    let ctx = instance.ctx().await;
    let mut entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    entries.reverse();
    let audited: Vec<_> = entries
        .iter()
        .filter_map(|entry| entry.action.strip_prefix("publish_mirror."))
        .collect();
    let expected = [
        "add",
        "edit",
        "edit",
        "edit",
        "edit",
        "publish",
        "publish",
        "epoch_bump",
        "delete",
    ];
    assert_eq!(audited, expected);
}
