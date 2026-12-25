//! The divergence view's domain layer (#295): a diverged ref fetched into a
//! private workspace, compared with its local counterpart, against a plain
//! bare repo standing in for the forge.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_mirror_external::access::ExternalMirror;
use gitquarry_mirror_external::divergence::{
    ChangeKind, DiffLimits, DiffPath, DivergenceRefused, FileDiff, MirrorRefName, Offsets, Pins, Side, TagKind,
    Workspace, private_ref,
};
use gitquarry_mirror_external::domain;
use gitquarry_test_support::{Work, ctx, git};
use std::path::{Path, PathBuf};

const MAIN: &str = "refs/heads/main";
const TOKEN: &str = "ghp_SENTINEL_DIVERGENCE_TOKEN";

/// A repo whose `main` is `base` plus one local commit, and a remote whose
/// `main` is `base` plus the commits each test adds through [`Self::remote_commit`].
struct Fixture {
    _root: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
    local_work: Work,
    _target_dir: tempfile::TempDir,
    target: PathBuf,
    remote_work: PathBuf,
    base: String,
}

impl Fixture {
    async fn new() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let ctx = ctx(root.path());
        let repo = ctx.create_repo("alice/diverged").await.unwrap().unwrap();
        let local_work = Work::new().await;
        let base = local_work
            .commit(&[("f.txt", "base\n"), ("keep.txt", "same\n")], "base")
            .await;

        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.git");
        git(
            target_dir.path(),
            &[
                "clone",
                "-q",
                "--bare",
                &local_work.path().to_string_lossy(),
                "target.git",
            ],
        )
        .await;
        let remote_work = target_dir.path().join("remote-work");
        git(
            target_dir.path(),
            &["clone", "-q", &target.to_string_lossy(), "remote-work"],
        )
        .await;

        local_work.commit(&[("f.txt", "local\n")], "local change").await;
        local_work.push(&repo, MAIN).await;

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
        let stored = domain::create(
            &ctx,
            &repo.uid,
            ExternalMirror {
                remote_url: "https://example.invalid/acme/target.git".to_string(),
                token: gitquarry_mirror_external::publish::MirrorToken::new(TOKEN.to_string()),
                enabled: true,
                label: "target".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mirror = ExternalMirror {
            remote_url: target.to_string_lossy().to_string(),
            ..stored
        };
        Fixture {
            _root: root,
            ctx,
            repo,
            mirror,
            local_work,
            _target_dir: target_dir,
            target,
            remote_work,
            base,
        }
    }

    /// Commits `files` on the remote's `main` and pushes it there.
    async fn remote_commit(&self, files: &[(&str, &[u8])], message: &str) -> String {
        for (path, content) in files {
            std::fs::write(self.remote_work.join(path), content).unwrap();
        }
        git(&self.remote_work, &["add", "-A"]).await;
        git(&self.remote_work, &["commit", "-q", "--allow-empty", "-m", message]).await;
        git(&self.remote_work, &["push", "-q", "origin", "HEAD:refs/heads/main"]).await;
        git(&self.remote_work, &["rev-parse", "HEAD"]).await
    }

    async fn open(&self, limits: DiffLimits) -> Result<Workspace, anyhow::Error> {
        self.open_ref(MAIN, None, limits).await
    }

    async fn open_ref(&self, name: &str, pins: Option<Pins<'_>>, limits: DiffLimits) -> anyhow::Result<Workspace> {
        Workspace::open(
            &self.ctx,
            &self.repo,
            &self.mirror,
            &name.parse::<MirrorRefName>().unwrap(),
            pins,
            limits,
        )
        .await
    }

    async fn served(&self) -> PathBuf {
        self.ctx.open_mirror(&self.repo).await.unwrap().path.clone()
    }
}

fn refused(error: &anyhow::Error) -> Option<&DivergenceRefused> {
    error.downcast_ref::<DivergenceRefused>()
}

async fn has_object(repo: &Path, sha: &str) -> bool {
    tokio::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["cat-file", "-e", sha])
        .status()
        .await
        .unwrap()
        .success()
}

#[tokio::test]
async fn a_diverged_branch_shows_its_base_both_sides_commits_and_files() {
    let f = Fixture::new().await;
    let r1 = f.remote_commit(&[("r.txt", b"one\n")], "remote one").await;
    let r2 = f.remote_commit(&[("f.txt", b"remote\n")], "remote two").await;
    let local = git(f.local_work.path(), &["rev-parse", "HEAD"]).await;
    let manifest_before = f.repo.remote.get_manifest().await.unwrap().0;
    // Before the workspace: it holds the repo's lock shared until it drops.
    let served = f.served().await;

    let workspace = f.open(DiffLimits::default()).await.unwrap();
    assert_eq!(workspace.sha(Side::Local), local);
    assert_eq!(workspace.sha(Side::Remote), r2);
    assert_eq!(
        workspace.private_ref(),
        format!("refs/gitquarry-mirror/{}/refs/heads/main", f.mirror.id)
    );
    assert_eq!(
        workspace.private_ref(),
        private_ref(&f.mirror.id, &MAIN.parse().unwrap())
    );
    let summary = workspace.summary(Offsets::default()).await.unwrap();
    assert_eq!(summary.ref_name, MAIN);
    assert_eq!(summary.local.sha, local);
    assert_eq!(summary.remote.sha, r2);
    assert!(summary.local.tag.is_none());
    let comparison = summary.comparison.unwrap();
    assert_eq!(comparison.merge_base.as_deref(), Some(f.base.as_str()));
    let shas = |page: &gitquarry_mirror_external::divergence::CommitPage| {
        page.commits.iter().map(|c| c.sha.clone()).collect::<Vec<_>>()
    };
    assert_eq!(shas(&comparison.local_commits), vec![local.clone()]);
    assert_eq!(shas(&comparison.remote_commits), vec![r2.clone(), r1.clone()]);
    assert_eq!(comparison.remote_commits.total, 2);
    assert!(!comparison.remote_commits.has_more());
    assert_eq!(comparison.remote_commits.commits[0].subject, "remote two");
    assert_eq!(comparison.remote_commits.commits[0].author, "Test Author");
    let files = |s: &gitquarry_mirror_external::divergence::FileSummary| {
        s.files.iter().map(|c| (c.kind, c.path.clone())).collect::<Vec<_>>()
    };
    assert_eq!(
        files(&comparison.local_files),
        vec![(ChangeKind::Modified, "f.txt".to_string())]
    );
    assert_eq!(
        files(&comparison.remote_files),
        vec![
            (ChangeKind::Modified, "f.txt".to_string()),
            (ChangeKind::Added, "r.txt".to_string())
        ]
    );
    match workspace
        .file_diff(Side::Remote, &"f.txt".parse::<DiffPath>().unwrap())
        .await
        .unwrap()
    {
        FileDiff::Text { patch, truncated } => {
            assert!(patch.contains("-base\n+remote\n"), "{patch}");
            assert!(!truncated);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        workspace
            .file_diff(Side::Local, &"keep.txt".parse::<DiffPath>().unwrap())
            .await
            .unwrap(),
        FileDiff::Unchanged
    );

    // The fetched objects stay in the workspace: the served mirror has no
    // private ref and no remote commit, the manifest is untouched, and the
    // remote is exactly what it was.
    let served_refs = git(&served, &["for-each-ref", "--format=%(refname)"]).await;
    assert!(!served_refs.contains("gitquarry-mirror"), "{served_refs}");
    assert!(!has_object(&served, &r2).await);
    assert_eq!(f.repo.remote.get_manifest().await.unwrap().0.refs, manifest_before.refs);
    let target_refs = git(&f.target, &["for-each-ref", "--format=%(refname) %(objectname)"]).await;
    assert_eq!(target_refs, format!("refs/heads/main {r2}"));
    drop(workspace);
    assert!(!has_object(&served, &r2).await);
}

#[tokio::test]
async fn commits_are_paginated_per_side() {
    let f = Fixture::new().await;
    for i in 0..12 {
        f.remote_commit(&[("n.txt", format!("{i}\n").as_bytes())], &format!("remote {i}"))
            .await;
    }
    let limits = DiffLimits {
        commits_per_page: 5,
        ..DiffLimits::default()
    };
    let workspace = f.open(limits).await.unwrap();
    let first = workspace.summary(Offsets::default()).await.unwrap().comparison.unwrap();
    assert_eq!(first.remote_commits.total, 12);
    assert_eq!(first.remote_commits.commits.len(), 5);
    assert_eq!(first.remote_commits.commits[0].subject, "remote 11");
    assert!(first.remote_commits.has_more());
    let last = workspace
        .summary(Offsets { local: 0, remote: 10 })
        .await
        .unwrap()
        .comparison
        .unwrap();
    let subjects: Vec<_> = last.remote_commits.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, ["remote 1", "remote 0"]);
    assert!(!last.remote_commits.has_more());
    let past = workspace
        .summary(Offsets { local: 0, remote: 50 })
        .await
        .unwrap()
        .comparison
        .unwrap();
    assert!(past.remote_commits.commits.is_empty());
}

/// Bytes no compressor shrinks much, so the pack is about this big.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

#[tokio::test]
async fn a_remote_larger_than_the_fetch_limit_is_refused() {
    let f = Fixture::new().await;
    f.remote_commit(&[("big.bin", &noise(512 << 10))], "big").await;
    let limits = DiffLimits {
        max_fetch_bytes: 64 << 10,
        ..DiffLimits::default()
    };
    let error = f.open(limits).await.err().unwrap();
    assert_eq!(refused(&error), Some(&DivergenceRefused::FetchTooLarge), "{error:#}");
}

#[tokio::test]
async fn binary_and_oversized_files_get_no_patch_and_a_long_patch_is_cut() {
    let f = Fixture::new().await;
    f.remote_commit(
        &[
            ("bin.dat", b"\x00\x01\x02binary\x00".as_slice()),
            ("long.txt", "line\n".repeat(2000).as_bytes()),
        ],
        "binary and long",
    )
    .await;
    let workspace = f
        .open(DiffLimits {
            max_file_diff_bytes: 1024,
            ..DiffLimits::default()
        })
        .await
        .unwrap();
    let path = |p: &str| p.parse::<DiffPath>().unwrap();
    assert_eq!(
        workspace.file_diff(Side::Remote, &path("bin.dat")).await.unwrap(),
        FileDiff::Binary
    );
    match workspace.file_diff(Side::Remote, &path("long.txt")).await.unwrap() {
        FileDiff::Text { patch, truncated } => {
            assert!(truncated);
            assert!(patch.len() <= 1024);
        }
        other => panic!("{other:?}"),
    }
    drop(workspace);

    let small_blobs = f
        .open(DiffLimits {
            max_blob_bytes: 1000,
            ..DiffLimits::default()
        })
        .await
        .unwrap();
    assert_eq!(
        small_blobs.file_diff(Side::Remote, &path("long.txt")).await.unwrap(),
        FileDiff::TooLarge { bytes: 10_000 }
    );
}

#[tokio::test]
async fn odd_file_names_are_listed_and_diffed_exactly() {
    let f = Fixture::new().await;
    let names = ["new\nline.txt", "with space.txt", "-leading-dash.txt", "*.txt"];
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (*n, b"odd\n".as_slice())).collect();
    f.remote_commit(&files, "odd names").await;
    let workspace = f.open(DiffLimits::default()).await.unwrap();
    let comparison = workspace.summary(Offsets::default()).await.unwrap().comparison.unwrap();
    let listed: Vec<&str> = comparison.remote_files.files.iter().map(|c| c.path.as_str()).collect();
    for name in names {
        assert!(listed.contains(&name), "{name:?} not in {listed:?}");
        match workspace
            .file_diff(Side::Remote, &name.parse::<DiffPath>().unwrap())
            .await
            .unwrap()
        {
            FileDiff::Text { patch, .. } => {
                assert!(patch.contains("+odd"), "{name:?}: {patch}");
                // A literal pathspec: `*.txt` names that one file, not every `.txt`.
                assert_eq!(patch.matches("diff --git").count(), 1, "{name:?}: {patch}");
            }
            other => panic!("{name:?}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn too_many_changed_files_are_capped() {
    let f = Fixture::new().await;
    let names: Vec<String> = (0..30).map(|i| format!("many-{i:02}.txt")).collect();
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), b"x\n".as_slice())).collect();
    f.remote_commit(&files, "many").await;
    let workspace = f
        .open(DiffLimits {
            max_files: 10,
            ..DiffLimits::default()
        })
        .await
        .unwrap();
    let comparison = workspace.summary(Offsets::default()).await.unwrap().comparison.unwrap();
    assert_eq!(comparison.remote_files.files.len(), 10);
    assert!(comparison.remote_files.truncated);
    assert!(!comparison.local_files.truncated);
}

#[tokio::test]
async fn a_side_that_moved_from_its_pin_is_refused() {
    let f = Fixture::new().await;
    let r1 = f.remote_commit(&[("r.txt", b"one\n")], "one").await;
    let local = git(f.local_work.path(), &["rev-parse", "HEAD"]).await;
    let pinned = Pins {
        local: &local,
        remote: &r1,
    };
    assert!(f.open_ref(MAIN, Some(pinned), DiffLimits::default()).await.is_ok());
    f.remote_commit(&[("r.txt", b"two\n")], "two").await;
    let error = f
        .open_ref(MAIN, Some(pinned), DiffLimits::default())
        .await
        .err()
        .unwrap();
    assert_eq!(refused(&error), Some(&DivergenceRefused::Moved(Side::Remote)));
    let stale_local = Pins {
        local: &f.base,
        remote: &r1,
    };
    let error = f
        .open_ref(MAIN, Some(stale_local), DiffLimits::default())
        .await
        .err()
        .unwrap();
    assert_eq!(refused(&error), Some(&DivergenceRefused::Moved(Side::Local)));
}

/// git writes no branch that isn't a commit, so the served mirror keeps the
/// commit from before, which this repo no longer has the branch at.
#[tokio::test]
async fn a_ref_git_refuses_to_write_here_is_compared_as_the_bucket_has_it() {
    let f = Fixture::new().await;
    let remote = f.remote_commit(&[("r.txt", b"one\n")], "remote").await;
    let before = git(f.local_work.path(), &["rev-parse", "HEAD"]).await;
    f.served().await;
    let blob = git(f.local_work.path(), &["rev-parse", "HEAD:f.txt"]).await;
    std::fs::write(f.local_work.git_dir().join(MAIN), format!("{blob}\n")).unwrap();
    f.local_work.push(&f.repo, MAIN).await;

    let workspace = f.open(DiffLimits::default()).await.unwrap();
    assert_eq!(workspace.sha(Side::Local), blob);
    let summary = workspace.summary(Offsets::default()).await.unwrap();
    assert_eq!(summary.local.commit, None);
    drop(workspace);

    let pins = Pins {
        local: &before,
        remote: &remote,
    };
    let error = f.open_ref(MAIN, Some(pins), DiffLimits::default()).await.err().unwrap();
    assert_eq!(refused(&error), Some(&DivergenceRefused::Moved(Side::Local)));
}

#[tokio::test]
async fn a_ref_missing_on_a_side_or_out_of_scope_is_refused() {
    let mut f = Fixture::new().await;
    git(&f.target, &["update-ref", "refs/heads/only-remote", &f.base]).await;
    let error = f
        .open_ref("refs/heads/nowhere", None, DiffLimits::default())
        .await
        .err()
        .unwrap();
    assert_eq!(refused(&error), Some(&DivergenceRefused::MissingRemote));
    let error = f
        .open_ref("refs/heads/only-remote", None, DiffLimits::default())
        .await
        .err()
        .unwrap();
    assert_eq!(refused(&error), Some(&DivergenceRefused::MissingLocal));
    f.mirror.branch_patterns = ["release/*".to_string()].into();
    let error = f.open(DiffLimits::default()).await.err().unwrap();
    assert_eq!(refused(&error), Some(&DivergenceRefused::OutOfScope));
}

#[tokio::test]
async fn a_failing_remote_never_echoes_the_token() {
    let mut f = Fixture::new().await;
    f.mirror.remote_url = format!("{}/does-not-exist.git", f.target.parent().unwrap().display());
    let error = f.open(DiffLimits::default()).await.err().unwrap();
    let text = format!("{error:#}");
    assert!(refused(&error).is_none(), "{text}");
    assert!(!text.contains(TOKEN), "{text}");

    // A forge on a host the instance no longer allows is refused before
    // anything is fetched, as the sync refuses it.
    f.mirror.remote_url = format!("https://user:{TOKEN}@not-allowed.invalid/acme/x.git");
    let text = format!("{:#}", f.open(DiffLimits::default()).await.err().unwrap());
    assert!(text.contains("not-allowed.invalid"), "{text}");
    assert!(!text.contains(TOKEN), "{text}");
}

/// A signed tag object without a real signature: only the armour's presence
/// is read, and `git mktag` checks the shape, not the signature.
async fn signed_looking_tag(work: &Path, commit: &str, name: &str) -> String {
    let body = format!(
        "object {commit}\ntype commit\ntag {name}\ntagger Test Author <test@example.com> 1700000000 +0000\n\nrelease\n-----BEGIN PGP SIGNATURE-----\n\nnot a real one\n-----END PGP SIGNATURE-----\n"
    );
    let mut child = tokio::process::Command::new("git")
        .current_dir(work)
        .arg("mktag")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use tokio::io::AsyncWriteExt;
    child.stdin.take().unwrap().write_all(body.as_bytes()).await.unwrap();
    let out = child.wait_with_output().await.unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[tokio::test]
async fn a_tag_shows_each_sides_kind_target_and_message() {
    let f = Fixture::new().await;
    let r1 = f.remote_commit(&[("r.txt", b"one\n")], "remote one").await;
    let tag = signed_looking_tag(&f.remote_work, &r1, "v1").await;
    git(&f.remote_work, &["update-ref", "refs/tags/v1", &tag]).await;
    git(&f.remote_work, &["push", "-q", "origin", "refs/tags/v1"]).await;
    let local = git(f.local_work.path(), &["rev-parse", "HEAD"]).await;
    git(f.local_work.path(), &["tag", "v1", &local]).await;
    f.local_work.push(&f.repo, MAIN).await;

    let workspace = f.open_ref("refs/tags/v1", None, DiffLimits::default()).await.unwrap();
    let summary = workspace.summary(Offsets::default()).await.unwrap();
    let local_tag = summary.local.tag.unwrap();
    assert_eq!(local_tag.kind, TagKind::Lightweight);
    assert_eq!(
        (local_tag.target.as_str(), local_tag.target_type.as_str()),
        (local.as_str(), "commit")
    );
    let remote_tag = summary.remote.tag.unwrap();
    assert_eq!(remote_tag.kind, TagKind::Signed);
    assert_eq!(remote_tag.target, r1);
    assert!(remote_tag.message.contains("not a real one"), "{}", remote_tag.message);
    assert_eq!(summary.remote.commit.as_deref(), Some(r1.as_str()));
    let comparison = summary.comparison.unwrap();
    assert_eq!(comparison.merge_base.as_deref(), Some(f.base.as_str()));
    assert_eq!(comparison.remote_commits.commits.len(), 1);
}
