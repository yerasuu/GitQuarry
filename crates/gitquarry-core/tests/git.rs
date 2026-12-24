use gitquarry_core::git::*;
use gitquarry_test_support::git;
use std::path::Path;

/// `git` with `stdin` piped in, kept local because the shared `git` can't
/// feed `hash-object --stdin`/`mktree`.
fn git_with_stdin(git_dir: &Path, args: &[&str], stdin: &str) -> String {
    use std::io::Write;
    let mut child = std::process::Command::new("git")
        .env("GIT_DIR", git_dir)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// One commit whose tree is exactly `files` (name -> content) — each
/// call gives the full tree, not a diff from the parent, so callers can
/// build genuinely diverging branches (different files touched, or the
/// same file with non-overlapping edits) instead of a trivial
/// fast-forward.
async fn commit_with_files(git_dir: &Path, parent: Option<&str>, files: &[(&str, &str)], message: &str) -> String {
    let mut tree_input = String::new();
    for (name, content) in files {
        let blob = git_with_stdin(git_dir, &["hash-object", "-w", "--stdin"], content);
        tree_input.push_str(&format!("100644 blob {blob}\t{name}\n"));
    }
    let tree = git_with_stdin(git_dir, &["mktree"], &tree_input);
    let mut args = vec!["commit-tree", tree.as_str()];
    if let Some(p) = parent {
        args.push("-p");
        args.push(p);
    }
    args.push("-m");
    args.push(message);
    git(git_dir, &args).await
}

#[tokio::test]
async fn merge_tree_is_clean_when_the_branches_touch_different_files() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let base = commit_with_files(&git_dir, None, &[("f.txt", "line1\n")], "base").await;
    let ours = commit_with_files(
        &git_dir,
        Some(&base),
        &[("f.txt", "line1\n"), ("g.txt", "ours file\n")],
        "ours",
    )
    .await;
    let theirs = commit_with_files(&git_dir, Some(&base), &[("f.txt", "line1\nmore\n")], "theirs").await;

    match merge_tree(&git_dir, &ours, &theirs, None).await.unwrap() {
        MergeTreeOutcome::Clean(tree) => assert!(!tree.is_empty()),
        MergeTreeOutcome::Conflicted(paths) => panic!("expected a clean merge, got conflicts: {paths:?}"),
    }
}

#[tokio::test]
async fn merge_tree_reports_conflicted_paths() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let base = commit_with_files(&git_dir, None, &[("f.txt", "line one\n")], "base").await;
    let ours = commit_with_files(&git_dir, Some(&base), &[("f.txt", "ours version\n")], "ours").await;
    let theirs = commit_with_files(&git_dir, Some(&base), &[("f.txt", "theirs version\n")], "theirs").await;

    match merge_tree(&git_dir, &ours, &theirs, None).await.unwrap() {
        MergeTreeOutcome::Conflicted(paths) => assert_eq!(paths, vec!["f.txt".to_string()]),
        MergeTreeOutcome::Clean(tree) => panic!("expected a conflict, got a clean tree: {tree}"),
    }
}

#[tokio::test]
async fn commit_tree_writes_a_commit_with_the_given_parents_and_message() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let base = commit_with_files(&git_dir, None, &[("f.txt", "line1\n")], "base").await;
    let ours = commit_with_files(
        &git_dir,
        Some(&base),
        &[("f.txt", "line1\n"), ("g.txt", "ours file\n")],
        "ours",
    )
    .await;
    let theirs = commit_with_files(&git_dir, Some(&base), &[("f.txt", "line1\nmore\n")], "theirs").await;

    let tree = match merge_tree(&git_dir, &ours, &theirs, None).await.unwrap() {
        MergeTreeOutcome::Clean(tree) => tree,
        MergeTreeOutcome::Conflicted(paths) => panic!("unexpected conflict: {paths:?}"),
    };

    // A leading `-` in the message must reach `-m` as its value, not get
    // parsed as a new flag.
    let identity = ("tester", "tester@example.com", "1700000000 +0000");
    let merge_sha = commit_tree(
        &git_dir,
        &tree,
        &[&ours, &theirs],
        "-merge message",
        identity,
        identity,
        None,
    )
    .await
    .unwrap();
    assert_eq!(merge_sha.len(), 40);

    let parents = git(&git_dir, &["log", "-1", "--format=%P", &merge_sha]).await;
    assert!(parents.contains(&ours[..8]), "{parents}");
    assert!(parents.contains(&theirs[..8]), "{parents}");
    let subject = git(&git_dir, &["log", "-1", "--format=%s", &merge_sha]).await;
    assert_eq!(subject, "-merge message");
}

#[tokio::test]
async fn oversized_new_blobs_flags_only_the_blob_over_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let sha = commit_with_files(
        &git_dir,
        None,
        &[("small.txt", "hi\n"), ("big.bin", &"x".repeat(200))],
        "init",
    )
    .await;

    let oversized = oversized_new_blobs(&git_dir, &sha, &[], 100).await.unwrap();
    assert_eq!(oversized.len(), 1);
    assert_eq!(oversized[0].0, "big.bin");
    assert_eq!(oversized[0].1, 200);
}

#[tokio::test]
async fn oversized_new_blobs_is_empty_under_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let sha = commit_with_files(&git_dir, None, &[("f.txt", "hello\n")], "init").await;

    let oversized = oversized_new_blobs(&git_dir, &sha, &[], 100).await.unwrap();
    assert!(oversized.is_empty());
}

#[tokio::test]
async fn oversized_new_blobs_ignores_a_blob_already_covered_by_have_tips() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let base = commit_with_files(&git_dir, None, &[("big.bin", &"x".repeat(200))], "base").await;
    let next = commit_with_files(&git_dir, Some(&base), &[("big.bin", &"x".repeat(200))], "next").await;

    // `base` already has the oversized blob; a push moving the tip from
    // `base` to `next` introduces no new blob at all.
    let oversized = oversized_new_blobs(&git_dir, &next, &[base], 100).await.unwrap();
    assert!(oversized.is_empty());
}

/// Object ids inside a pack, from its `.idx` via `git show-index`.
fn pack_object_ids(pack: &PackFiles) -> Vec<String> {
    let listing = std::process::Command::new("git")
        .args(["show-index"])
        .stdin(std::fs::File::open(&pack.idx_path).unwrap())
        .output()
        .unwrap();
    assert!(listing.status.success());
    let mut ids: Vec<String> = String::from_utf8(listing.stdout)
        .unwrap()
        .lines()
        .map(|line| line.split(' ').nth(1).unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn pack_objects_for_tips_packs_every_new_tip_into_one_pack() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let base = commit_with_files(&git_dir, None, &[("f.txt", "base\n")], "base").await;
    let one = commit_with_files(&git_dir, Some(&base), &[("f.txt", "one\n")], "one").await;
    let two = commit_with_files(&git_dir, Some(&base), &[("f.txt", "two\n")], "two").await;
    let out = tempfile::tempdir().unwrap();

    let pack = pack_objects_for_tips(&git_dir, [one.as_str(), two.as_str()], &[base], out.path(), None)
        .await
        .unwrap()
        .expect("two new commits make a pack");
    // Each new commit brings its commit, tree and blob; nothing of `base`.
    let ids = pack_object_ids(&pack);
    assert_eq!(ids.len(), 6, "{ids:?}");
    assert!(ids.contains(&one) && ids.contains(&two));
}

#[tokio::test]
async fn pack_objects_for_tips_makes_no_pack_when_nothing_is_new() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let base = commit_with_files(&git_dir, None, &[("f.txt", "base\n")], "base").await;
    let out = tempfile::tempdir().unwrap();

    let pack = pack_objects_for_tips(&git_dir, [base.as_str()], std::slice::from_ref(&base), out.path(), None)
        .await
        .unwrap();
    assert!(pack.is_none());
    let leftover_packs = std::fs::read_dir(out.path())
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "pack")
        })
        .count();
    assert_eq!(leftover_packs, 0, "no header-only pack left");
}

#[tokio::test]
async fn pack_objects_for_tips_refuses_a_tip_that_isnt_a_sha() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let base = commit_with_files(&git_dir, None, &[("f.txt", "base\n")], "base").await;
    let out = tempfile::tempdir().unwrap();

    for tip in ["--all", "^HEAD", "HEAD"] {
        assert!(
            pack_objects_for_tips(&git_dir, [tip], std::slice::from_ref(&base), out.path(), None)
                .await
                .is_err(),
            "{tip}"
        );
    }
    assert!(
        pack_objects_for_tips(&git_dir, [base.as_str()], &["--all".to_string()], out.path(), None)
            .await
            .is_err()
    );
}

/// The exclusions ride on stdin: thousands of existing tips, past what a
/// single argv holds once each is a `^<sha>` argument, still pack only the
/// new commit.
#[tokio::test]
async fn pack_objects_for_tips_takes_thousands_of_existing_tips() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let base = commit_with_files(&git_dir, None, &[("f.txt", "base\n")], "base").await;
    let next = commit_with_files(&git_dir, Some(&base), &[("f.txt", "base\n")], "next").await;
    let mut have_tips = vec![base.clone(); 60_000];
    have_tips.push(base);
    let out = tempfile::tempdir().unwrap();

    let pack = pack_objects_for_tips(&git_dir, [next.as_str()], &have_tips, out.path(), None)
        .await
        .unwrap()
        .expect("the new commit makes a pack");
    assert_eq!(pack_object_ids(&pack), vec![next]);
}

/// Without a limit the same pack is made: what big blobs need is legitimate
/// until the operator says otherwise.
#[tokio::test]
async fn pack_objects_for_tips_is_stopped_past_the_memory_it_is_given() {
    let work = gitquarry_test_support::Work::new().await;
    // Alike and incompressible, so that git holds several of them for as long as
    // it takes to look for deltas: seconds, where the watch looks every 100 ms.
    let mut state = 1_u64;
    let noise: String = std::iter::repeat_with(|| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        char::from(b' ' + (state >> 58) as u8)
    })
    .take(24 << 20)
    .collect();
    let versions: Vec<(String, String)> = (0..4).map(|n| (format!("v{n}"), format!("{n}{noise}"))).collect();
    let files: Vec<(&str, &str)> = versions
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    let tip = work.commit(&files, "big").await;
    let out = tempfile::tempdir().unwrap();

    let err = pack_objects_for_tips(&work.git_dir(), [tip.as_str()], &[], out.path(), Some(32 << 20))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("pack_max_memory_mib"), "{err:#}");

    let pack = pack_objects_for_tips(&work.git_dir(), [tip.as_str()], &[], out.path(), None)
        .await
        .unwrap()
        .expect("a pack of the commit");
    assert_eq!(pack_object_ids(&pack).len(), 6);
}

/// What a peer sent is packed again to fork it, and the peer chooses how much
/// memory that takes.
#[tokio::test]
async fn pack_all_objects_is_stopped_past_the_memory_it_is_given() {
    let work = gitquarry_test_support::Work::new().await;
    let big: Vec<(String, String)> = (0..4)
        .map(|n| (format!("v{n}"), n.to_string().repeat(24 << 20)))
        .collect();
    let files: Vec<(&str, &str)> = big.iter().map(|(name, text)| (name.as_str(), text.as_str())).collect();
    work.commit(&files, "big").await;
    git(work.path(), &["tag", "-a", "-m", "one", "v1"]).await;
    let out = tempfile::tempdir().unwrap();

    let err = pack_all_objects(&work.git_dir(), out.path(), 64 << 20)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("67108864 bytes of memory"), "{err:#}");

    let limit = PeerFetchLimits::default().max_memory_bytes;
    let pack = pack_all_objects(&work.git_dir(), out.path(), limit)
        .await
        .unwrap()
        .expect("a pack of the tag, its commit, the tree and the files");
    assert_eq!(pack_object_ids(&pack).len(), 7);
}

#[tokio::test]
async fn pack_all_objects_makes_no_pack_of_a_repo_without_refs() {
    let work = gitquarry_test_support::Work::new().await;
    let out = tempfile::tempdir().unwrap();

    let limit = PeerFetchLimits::default().max_memory_bytes;
    let pack = pack_all_objects(&work.git_dir(), out.path(), limit).await.unwrap();

    assert!(pack.is_none(), "{pack:?}");
    assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 0);
}
