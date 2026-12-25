//! `gitquarry pre-receive-hook` run as the real binary, the way `git
//! receive-pack` runs it on every push to a mirror: env vars naming the
//! bucket/repo/actor, `<old> <new> <ref>` lines on stdin, and the exit code
//! deciding whether git accepts the push. What is asserted is what a pusher
//! gets: which protected-ref updates are refused, and whether `refs.json`
//! in the bucket moved.

use gitquarry_core::app::Locks;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{Group, GroupIndexes, Permission, User};
use gitquarry_core::crypto::{Cipher, bootstrap};
use gitquarry_core::maintenance::repack::{RepackOutcome, repack_repo};
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig};
use gitquarry_core::storage::remote::{Manifest, Remote};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::backend;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use tempfile::TempDir;

const PASSPHRASE: &str = "hunter2";

enum Owner {
    Alice,
    /// Group `acme`: alice is an `Owner` member, bob only a `Developer`.
    Acme,
    Nobody,
}

/// A repo whose `main` branch and `v1`/`v2` tags are protected, seeded with
/// `main`, `dev` and `v1` all at `base`. `child` descends from `base`;
/// `unrelated` shares no history with it, so moving a ref there is a
/// force-push.
struct Fixture {
    dir: TempDir,
    git_dir: PathBuf,
    repo_uid: Uid,
    /// Whether the toml names the files engine; readers must match it.
    files: bool,
    base: String,
    child: String,
    unrelated: String,
}

fn git(git_dir: &Path, args: &[&str], stdin: &str) -> String {
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

async fn put_user(backend: &dyn Backend, cipher: &Cipher, name: &str, is_admin: bool) -> User {
    let user = User {
        uid: Uid::new(),
        username: name.to_string(),
        is_admin,
        ..Default::default()
    };
    let _ = access::put_user(backend, cipher, &user, None).await.unwrap();
    user
}

impl Fixture {
    async fn new(object_format: &str, owner: Owner) -> Self {
        Self::with_engine(object_format, owner, "redb").await
    }

    /// `engine = "files"` variant for tests that race two hook processes:
    /// redb holds an exclusive file lock, so only one hook could open the
    /// bucket at a time and the second one died with an internal error.
    async fn with_engine(object_format: &str, owner: Owner, engine: &str) -> Self {
        Self::with_engine_and_hooks(object_format, owner, engine, "").await
    }

    /// Same, with extra lines appended to the `[buckets.*]` file (for
    /// `[hooks]` and friends).
    async fn with_engine_and_hooks(object_format: &str, owner: Owner, engine: &str, hooks: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join("mirror.git");
        let out = Command::new("git")
            .args(["init", "--quiet", "--bare", &format!("--object-format={object_format}")])
            .arg(&git_dir)
            .status()
            .unwrap();
        assert!(out.success());
        let tree = git(&git_dir, &["mktree"], "");
        let base = git(&git_dir, &["commit-tree", "--no-gpg-sign", "-m", "base", &tree], "");
        let child = git(
            &git_dir,
            &["commit-tree", "--no-gpg-sign", "-p", &base, "-m", "child", &tree],
            "",
        );
        let unrelated = git(
            &git_dir,
            &["commit-tree", "--no-gpg-sign", "-m", "unrelated", &tree],
            "",
        );

        let bucket = dir.path().join("bucket");
        std::fs::create_dir(&bucket).unwrap();
        gitquarry_test_support::private_file::write_private(
            dir.path().join("gitquarry.toml"),
            format!(
                "[buckets.main]\ndriver = \"local\"\nengine = {engine:?}\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n{hooks}",
                bucket.to_string_lossy()
            ),
        )
        .unwrap();

        let repo_uid = Uid::new();
        {
            // Dropped before the binary runs: redb holds an exclusive lock.
            let backend = match engine {
                "files" => {
                    // Bootstrap with the SAME engine the hook will open:
                    // seeding a files bucket through redb leaves an
                    // s3db.redb object behind that files then refuses.
                    gitquarry_test_support::files_backend(&bucket)
                }
                _ => backend(&bucket),
            };
            let cipher = Arc::new(
                bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
                    .await
                    .unwrap(),
            );
            let alice = put_user(backend.as_ref(), &cipher, "alice", false).await;
            let bob = put_user(backend.as_ref(), &cipher, "bob", false).await;
            put_user(backend.as_ref(), &cipher, "root", true).await;
            let acme = Group {
                uid: Uid::new(),
                name: "acme".to_string(),
                members: BTreeMap::from([(alice.uid.clone(), Permission::Owner), (bob.uid, Permission::Developer)]),
                ..Default::default()
            };
            let _ = access::put_group(backend.as_ref(), &cipher, &acme, None).await.unwrap();
            // The hook finds the owning group by uid, the index
            // `domain::group::create` claims right after the group itself.
            assert!(acme.claim_uid(backend.as_ref(), &cipher).await.unwrap());

            let config = RepoConfig {
                uid: repo_uid.clone(),
                full_name: "acme/widgets".to_string(),
                owner: match owner {
                    Owner::Alice => Some(OwnerRef::User(alice.uid)),
                    Owner::Acme => Some(OwnerRef::Group(acme.uid)),
                    Owner::Nobody => None,
                },
                protected_branches: BTreeSet::from(["main".to_string()]),
                protected_tags: BTreeSet::from(["v1".to_string(), "v2".to_string()]),
                ..Default::default()
            };
            let _ = settings::put_repo_config(backend.as_ref(), repo_uid.as_str(), &config, None, &cipher)
                .await
                .unwrap();
            let manifest = Manifest {
                refs: ["refs/heads/main", "refs/heads/dev", "refs/tags/v1"]
                    .into_iter()
                    .map(|r| (r.to_string(), base.clone()))
                    .collect(),
                head: Some("refs/heads/main".to_string()),
            };
            for (name, sha) in &manifest.refs {
                git(&git_dir, &["update-ref", name, sha], "");
            }
            let _ = Remote::new(backend, format!("repos/{repo_uid}"), cipher)
                .put_manifest(&manifest, None)
                .await
                .unwrap();
        }

        Fixture {
            dir,
            git_dir,
            repo_uid,
            files: engine == "files",
            base,
            child,
            unrelated,
        }
    }

    fn zero(&self) -> String {
        "0".repeat(self.base.len())
    }

    /// Opens the bucket the same engine the toml names: a mismatched
    /// reader either locks the bucket (redb) or refuses its leftovers.
    fn reader_backend(&self) -> Arc<dyn Backend> {
        if self.files {
            gitquarry_test_support::files_backend(&self.dir.path().join("bucket"))
        } else {
            backend(&self.dir.path().join("bucket"))
        }
    }

    /// Runs the hook the way `receive-pack` would, and moves the mirror's
    /// refs as it does once the hook accepts; `Err` carries the hook's stderr
    /// (where the rejection reason is logged) when it refuses the push.
    fn push(&self, actor: Option<&str>, input: &str) -> Result<(), String> {
        let child = self.spawn_hook(actor, input);
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if !out.status.success() {
            return Err(stderr);
        }
        let moves: String = input
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let (old, new, name) = (fields.next()?, fields.next()?, fields.next()?);
                Some(if new == self.zero() {
                    format!("delete {name} {old}\n")
                } else {
                    format!("update {name} {new} {old}\n")
                })
            })
            .collect();
        git(&self.git_dir, &["update-ref", "--stdin"], &moves);
        Ok(())
    }

    /// Spawns the hook without waiting, for tests that race two pushes.
    /// Stdin is already fed and closed; the caller only waits.
    fn spawn_hook(&self, actor: Option<&str>, input: &str) -> std::process::Child {
        let path = std::env::var_os("PATH").unwrap_or_default();
        self.spawn_hook_with_path(actor, input, &path)
    }

    fn spawn_hook_with_path(&self, actor: Option<&str>, input: &str, path: &OsStr) -> std::process::Child {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gitquarry"));
        cmd.arg("pre-receive-hook")
            .env("GITQUARRY_BUCKET", "main")
            .env("GITQUARRY_REPO_UID", self.repo_uid.as_str())
            .env("GITQUARRY_CONFIG", self.dir.path().join("gitquarry.toml"))
            .env("GIT_DIR", &self.git_dir)
            .env("NO_COLOR", "1")
            .env("PATH", path)
            .env_remove("RUST_LOG")
            .env_remove("GITQUARRY_ACTOR")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(actor) = actor {
            cmd.env("GITQUARRY_ACTOR", actor);
        }
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child
    }

    async fn remote(&self) -> Remote {
        let backend = self.reader_backend();
        let cipher = Arc::new(bootstrap::open_cipher(backend.as_ref(), PASSPHRASE).await.unwrap());
        Remote::new(backend, format!("repos/{}", self.repo_uid), cipher)
    }

    async fn refs(&self) -> BTreeMap<String, String> {
        self.remote().await.get_manifest().await.unwrap().0.refs
    }

    /// Packs the hook uploaded to the repo in the bucket.
    async fn packs(&self) -> Vec<String> {
        self.remote().await.list_pack_names().await.unwrap()
    }

    fn initial_refs(&self) -> BTreeMap<String, String> {
        ["refs/heads/main", "refs/heads/dev", "refs/tags/v1"]
            .into_iter()
            .map(|r| (r.to_string(), self.base.clone()))
            .collect()
    }

    async fn assert_rejected(&self, actor: Option<&str>, input: &str, reason: &str) {
        let stderr = self.push(actor, input).expect_err("push should be rejected");
        assert!(stderr.contains(reason), "expected {reason:?} in:\n{stderr}");
        assert_eq!(
            self.refs().await,
            self.initial_refs(),
            "a rejected push leaves refs.json alone"
        );
    }
}

/// The hook log grows one line per push forever otherwise: past the
/// configured cap it rotates to `gitquarry-hook.log.1` (previous rotation
/// replaced, so two generations at most).
#[tokio::test]
async fn the_hook_log_rotates_past_the_configured_cap() {
    let f = Fixture::with_engine_and_hooks("sha1", Owner::Alice, "redb", "\n[hooks]\nlog_max_mib = 1\n").await;
    let log = f.git_dir.join("gitquarry-hook.log");
    std::fs::write(&log, vec![b'x'; 2 * 1024 * 1024]).unwrap();

    f.push(Some("alice"), &format!("{} {} refs/heads/dev\n", f.base, f.child))
        .unwrap();

    let rotated = f.git_dir.join("gitquarry-hook.log.1");
    assert_eq!(
        std::fs::metadata(&rotated).map(|m| m.len()).unwrap_or(0),
        2 * 1024 * 1024,
        "the oversized log moved to .1"
    );
    assert!(
        std::fs::metadata(&log).map(|m| m.len()).unwrap_or(u64::MAX) < 2 * 1024 * 1024,
        "the fresh log is the one being appended"
    );

    // Second rotation: the old .1 is replaced, not accumulated.
    std::fs::write(&log, vec![b'y'; 2 * 1024 * 1024]).unwrap();
    f.push(Some("alice"), &format!("{} {} refs/heads/main\n", f.base, f.child))
        .unwrap();
    assert_eq!(
        std::fs::metadata(&rotated).map(|m| m.len()).unwrap_or(0),
        2 * 1024 * 1024
    );
}

#[tokio::test]
async fn a_non_owner_cant_push_to_a_protected_branch_even_a_fast_forward() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let input = format!("{} {} refs/heads/main\n", f.base, f.child);
    f.assert_rejected(
        Some("bob"),
        &input,
        "protected branch 'main': only an owner may push directly",
    )
    .await;
}

#[tokio::test]
async fn the_repo_owner_can_fast_forward_a_protected_branch() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    f.push(Some("alice"), &format!("{} {} refs/heads/main\n", f.base, f.child))
        .unwrap();
    assert_eq!(f.refs().await["refs/heads/main"], f.child);
}

#[tokio::test]
async fn not_even_the_owner_can_force_push_a_protected_branch() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let input = format!("{} {} refs/heads/main\n", f.base, f.unrelated);
    f.assert_rejected(
        Some("alice"),
        &input,
        "protected branch 'main': can't be moved/force-pushed",
    )
    .await;
}

#[tokio::test]
async fn not_even_the_owner_can_delete_a_protected_branch() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let input = format!("{} {} refs/heads/main\n", f.base, f.zero());
    f.assert_rejected(Some("alice"), &input, "protected branch 'main': can't be deleted")
        .await;
}

#[tokio::test]
async fn a_protected_tag_never_moves_even_to_a_descendant() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let input = format!("{} {} refs/tags/v1\n", f.base, f.child);
    f.assert_rejected(Some("alice"), &input, "protected tag 'v1': can't be moved/force-pushed")
        .await;
}

#[tokio::test]
async fn a_protected_tag_cant_be_deleted() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let input = format!("{} {} refs/tags/v1\n", f.base, f.zero());
    f.assert_rejected(Some("alice"), &input, "protected tag 'v1': can't be deleted")
        .await;
}

#[tokio::test]
async fn the_owner_can_create_a_protected_tag_that_doesnt_exist_yet() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    f.push(Some("alice"), &format!("{} {} refs/tags/v2\n", f.zero(), f.base))
        .unwrap();
    assert_eq!(f.refs().await["refs/tags/v2"], f.base);
}

#[tokio::test]
async fn a_global_admin_can_push_to_someone_elses_protected_branch() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    f.push(Some("root"), &format!("{} {} refs/heads/main\n", f.base, f.child))
        .unwrap();
    assert_eq!(f.refs().await["refs/heads/main"], f.child);
}

#[tokio::test]
async fn only_an_owner_member_of_the_owning_group_can_push_protected() {
    let f = Fixture::new("sha1", Owner::Acme).await;
    let input = format!("{} {} refs/heads/main\n", f.base, f.child);
    f.assert_rejected(Some("bob"), &input, "only an owner may push directly")
        .await;
    f.push(Some("alice"), &input).unwrap();
    assert_eq!(f.refs().await["refs/heads/main"], f.child);
}

#[tokio::test]
async fn a_repo_without_an_owner_denies_protected_pushes_to_everyone_but_admins() {
    let f = Fixture::new("sha1", Owner::Nobody).await;
    let input = format!("{} {} refs/heads/main\n", f.base, f.child);
    f.assert_rejected(Some("alice"), &input, "only an owner may push directly")
        .await;
}

#[tokio::test]
async fn an_anonymous_push_to_a_protected_branch_is_denied() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let input = format!("{} {} refs/heads/main\n", f.base, f.child);
    f.assert_rejected(None, &input, "only an owner may push directly").await;
}

#[tokio::test]
async fn protection_matches_the_exact_short_name_under_its_own_prefix() {
    // `main` is a protected *branch*: a tag named `main`, a branch nested
    // under `feature/main`, and the unprotected `dev` (force-pushed here)
    // are all free for a non-owner — protection is keyed by the name under
    // `refs/heads/`/`refs/tags/`, never by the last path segment.
    let f = Fixture::new("sha1", Owner::Alice).await;
    let zero = f.zero();
    let input = format!(
        "{} {} refs/heads/dev\n\n{zero} {} refs/tags/main\n{zero} {} refs/heads/feature/main\n",
        f.base, f.unrelated, f.base, f.child
    );
    f.push(Some("bob"), &input).unwrap();
    let refs = f.refs().await;
    assert_eq!(refs["refs/heads/dev"], f.unrelated);
    assert_eq!(refs["refs/tags/main"], f.base);
    assert_eq!(refs["refs/heads/feature/main"], f.child);
    assert_eq!(refs["refs/heads/main"], f.base);
}

#[tokio::test]
async fn malformed_lines_are_skipped_without_hiding_the_well_formed_ones() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    f.push(Some("bob"), "garbage\naaa bbb\n\n").unwrap();
    assert_eq!(f.refs().await, f.initial_refs(), "no ref update, nothing to do");

    let input = format!("garbage\n{} {} refs/heads/main\naaa bbb\n", f.base, f.child);
    f.assert_rejected(Some("bob"), &input, "only an owner may push directly")
        .await;
}

#[tokio::test]
async fn a_truncated_zero_sha_is_not_taken_for_a_deletion() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let input = format!("{} {} refs/heads/dev\n", f.base, "0".repeat(39));
    assert!(f.push(Some("alice"), &input).is_err());
    assert_eq!(f.refs().await, f.initial_refs());
}

#[tokio::test]
async fn sha256_zero_shas_mark_deletions_and_creations_too() {
    let f = Fixture::new("sha256", Owner::Alice).await;
    assert_eq!(f.zero().len(), 64);
    let input = format!("{} {} refs/heads/main\n", f.base, f.zero());
    f.assert_rejected(Some("alice"), &input, "protected branch 'main': can't be deleted")
        .await;

    // Accepted only if the hook compares the missing ref against a 64-wide
    // zero sha, not git's 40-wide SHA-1 one.
    f.push(Some("alice"), &format!("{} {} refs/tags/v2\n", f.zero(), f.base))
        .unwrap();
    assert_eq!(f.refs().await["refs/tags/v2"], f.base);
}

#[tokio::test]
async fn a_tag_pushed_first_into_an_empty_repo_never_becomes_head() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let remote = || async {
        let backend = backend(&f.dir.path().join("bucket"));
        let cipher = Arc::new(bootstrap::open_cipher(backend.as_ref(), PASSPHRASE).await.unwrap());
        Remote::new(backend, format!("repos/{}", f.repo_uid), cipher)
    };
    {
        let remote = remote().await;
        let (_seeded, etag) = remote.get_manifest().await.unwrap();
        let _ = remote
            .put_manifest(&Manifest::default(), etag.as_deref())
            .await
            .unwrap();
    }
    let zero = f.zero();

    f.push(Some("alice"), &format!("{zero} {} refs/tags/v0\n", f.base))
        .unwrap();
    assert_eq!(remote().await.get_manifest().await.unwrap().0.head, None);

    f.push(Some("alice"), &format!("{zero} {} refs/heads/trunk\n", f.base))
        .unwrap();
    assert_eq!(
        remote().await.get_manifest().await.unwrap().0.head.as_deref(),
        Some("refs/heads/trunk")
    );
}

#[tokio::test]
async fn deleting_an_unprotected_branch_removes_it_from_refs_json() {
    let f = Fixture::new("sha256", Owner::Alice).await;
    f.push(Some("bob"), &format!("{} {} refs/heads/dev\n", f.base, f.zero()))
        .unwrap();
    assert!(!f.refs().await.contains_key("refs/heads/dev"));
}

/// Decision #278: `git push :refs/tags/<tag>` is refused while the tag has a
/// release, and goes through once the release is deleted.
#[tokio::test]
async fn a_tag_with_a_release_cant_be_deleted_until_its_release_is() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let remote = || async {
        let backend = backend(&f.dir.path().join("bucket"));
        let cipher = Arc::new(bootstrap::open_cipher(backend.as_ref(), PASSPHRASE).await.unwrap());
        Remote::new(backend, format!("repos/{}", f.repo_uid), cipher)
    };
    f.push(Some("bob"), &format!("{} {} refs/tags/rel\n", f.zero(), f.base))
        .unwrap();
    {
        let release = gitquarry_core::storage::remote::ReleaseMeta {
            tag: "rel".to_string(),
            title: "rel".to_string(),
            ..Default::default()
        };
        let _ = remote().await.put_release(&release, None).await.unwrap();
    }

    let deletion = format!("{} {} refs/tags/rel\n", f.base, f.zero());
    let stderr = f.push(Some("bob"), &deletion).expect_err("push should be rejected");
    assert!(
        stderr.contains("tag 'rel' has a release, delete the release first"),
        "{stderr}"
    );
    assert_eq!(f.refs().await["refs/tags/rel"], f.base);

    remote().await.delete_release("rel").await.unwrap();
    f.push(Some("bob"), &deletion).unwrap();
    assert!(!f.refs().await.contains_key("refs/tags/rel"));
}

/// kb #211: a push whose projected refs.json would exceed s3db's object
/// ceiling is refused BEFORE any pack is uploaded — otherwise the hook
/// would drag hundreds of megabytes of unreachable packs into the bucket
/// and fail the CAS put at the end anyway. The message names the size and
/// the escape hatch, and the manifest stays untouched.
#[tokio::test]
async fn a_push_whose_manifest_would_exceed_the_object_limit_is_refused_before_any_pack_lands() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let zero = f.zero();
    // ~70 bytes of msgpack per entry; 8000 new refs project past 256 KiB.
    let input: String = (0..8000)
        .map(|i| format!("{zero} {} refs/heads/b{i}\n", f.base))
        .collect();
    let stderr = f.push(Some("alice"), &input).expect_err("push should be rejected");
    assert!(
        stderr.contains("object limit"),
        "rejection should name the limit, got: {stderr}"
    );
    assert_eq!(f.refs().await, f.initial_refs(), "no pack, no manifest change");
}

/// Just under the ceiling the same machinery lets the push through — the
/// check measures the projected manifest, not a hard ref count.
#[tokio::test]
async fn a_push_right_below_the_manifest_ceiling_still_lands() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let zero = f.zero();
    // 1500 new refs (~105 KiB projected) plus the initial ones: under the
    // 256 KiB object ceiling, accepted.
    let input: String = (0..1500)
        .map(|i| format!("{zero} {} refs/heads/c{i}\n", f.base))
        .collect();
    f.push(Some("alice"), &input).unwrap();
    let refs = f.refs().await;
    assert_eq!(refs.len(), 3 + 1500);
}

/// kb #210: two pushes racing on disjoint refs both land. Whichever put
/// hits the CAS conflict first re-reads the winner's manifest, verifies
/// none of ITS OWN `old` tips moved, and re-puts with the concurrent
/// push's refs merged in — no lost update, no `Stale` bounce to a client
/// whose push was actually fine.
#[tokio::test]
async fn two_concurrent_pushes_on_disjoint_refs_both_land() {
    let f = Fixture::with_engine("sha1", Owner::Alice, "files").await;
    let zero = f.zero();
    f.push(Some("alice"), &format!("{zero} {} refs/heads/one\n", f.child))
        .unwrap();
    let a = f.spawn_hook(Some("alice"), &format!("{zero} {} refs/heads/three\n", f.child));
    let b = f.spawn_hook(Some("bob"), &format!("{zero} {} refs/heads/two\n", f.child));
    let (out_a, out_b) = {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send(b.wait_with_output().unwrap()).unwrap();
        });
        let a_out = a.wait_with_output().unwrap();
        (a_out, rx.recv().unwrap())
    };
    assert!(
        out_a.status.success() && out_b.status.success(),
        "a: {}\nb: {}",
        String::from_utf8_lossy(&out_a.stderr),
        String::from_utf8_lossy(&out_b.stderr),
    );
    let refs = f.refs().await;
    assert_eq!(refs["refs/heads/three"], f.child);
    assert_eq!(refs["refs/heads/two"], f.child);
}

/// A `git` for the hook's `PATH` that waits before packing: it holds a push
/// between reading `refs.json` and uploading its pack.
#[cfg(unix)]
struct HeldPacking {
    path: std::ffi::OsString,
    reached: PathBuf,
    go: PathBuf,
}

#[cfg(unix)]
impl HeldPacking {
    fn new(dir: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let (reached, go) = (dir.join("reached"), dir.join("go"));
        let real_path = std::env::var_os("PATH").unwrap();
        let script = format!(
            "#!/bin/sh\nPATH='{path}'\ncase \" $* \" in *' pack-objects '*)\n  : > '{reached}'\n  i=0\n  \
             while [ ! -e '{go}' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done;;\nesac\nexec git \"$@\"\n",
            path = real_path.to_string_lossy(),
            reached = reached.display(),
            go = go.display(),
        );
        let waiting_git = bin.join("git");
        std::fs::write(&waiting_git, script).unwrap();
        std::fs::set_permissions(&waiting_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&real_path))).unwrap();
        HeldPacking { path, reached, go }
    }

    async fn wait(&self) {
        for _ in 0..600 {
            if self.reached.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the push never got to packing its objects");
    }

    fn release(&self) {
        std::fs::write(&self.go, "").unwrap();
    }
}

/// A push may delete a branch that isn't HEAD, but not one that became HEAD
/// after its checks ran: the retry over the winner's manifest would leave the
/// repo with no default branch.
#[cfg(unix)]
#[tokio::test]
async fn a_push_deleting_a_branch_that_became_head_meanwhile_is_refused() {
    let f = Fixture::with_engine("sha1", Owner::Alice, "files").await;
    let packing = HeldPacking::new(f.dir.path());
    let input = format!(
        "{base} {zero} refs/heads/dev\n{zero} {child} refs/heads/new\n",
        base = f.base,
        zero = f.zero(),
        child = f.child,
    );
    let push = f.spawn_hook_with_path(Some("alice"), &input, &packing.path);
    packing.wait().await;
    let remote = f.remote().await;
    let (mut manifest, etag) = remote.get_manifest().await.unwrap();
    manifest.head = Some("refs/heads/dev".to_string());
    assert_eq!(remote.put_manifest(&manifest, etag.as_deref()).await.unwrap(), Cas::Ok);
    packing.release();

    let out = push.wait_with_output().unwrap();

    assert!(!out.status.success(), "the push deleted the default branch");
    let (after, _) = remote.get_manifest().await.unwrap();
    assert_eq!(after, manifest);
}

/// A push leaves out of its pack what the refs it read already reach. When
/// one of those is deleted and repacked away before the push lands, the push
/// has to bring those objects itself.
#[cfg(unix)]
#[tokio::test]
async fn a_push_built_on_a_branch_deleted_and_repacked_meanwhile_brings_its_history() {
    let f = Fixture::with_engine("sha1", Owner::Alice, "files").await;
    let backend = f.reader_backend();
    let cipher = Arc::new(bootstrap::open_cipher(backend.as_ref(), PASSPHRASE).await.unwrap());
    let remote = Remote::new(backend.clone(), format!("repos/{}", f.repo_uid), cipher.clone());
    let scratch = tempfile::tempdir().unwrap();
    let base = gitquarry_core::git::pack_objects_for_push(&f.git_dir, &f.base, &[], scratch.path())
        .await
        .unwrap()
        .unwrap();
    remote
        .upload_pack(&base.base_name, &base.pack_path, &base.idx_path)
        .await
        .unwrap();
    f.push(Some("alice"), &format!("{} {} refs/heads/dev\n", f.base, f.child))
        .unwrap();
    let tree = git(&f.git_dir, &["mktree"], "");
    let tip = git(
        &f.git_dir,
        &["commit-tree", "--no-gpg-sign", "-p", &f.child, "-m", "tip", &tree],
        "",
    );

    let packing = HeldPacking::new(f.dir.path());
    let push = f.spawn_hook_with_path(
        Some("alice"),
        &format!("{} {tip} refs/heads/new\n", f.zero()),
        &packing.path,
    );
    packing.wait().await;
    let (mut manifest, etag) = remote.get_manifest().await.unwrap();
    manifest.refs.remove("refs/heads/dev");
    assert_eq!(remote.put_manifest(&manifest, etag.as_deref()).await.unwrap(), Cas::Ok);
    let outcome = repack_repo(
        &backend,
        &cipher,
        &f.repo_uid,
        gitquarry_core::git::DEFAULT_MAX_PACK_SIZE_BYTES,
        &Locks::default(),
        async |_, _, _| Ok(Vec::new()),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, RepackOutcome::Repacked { .. }), "{outcome:?}");
    packing.release();

    let out = push.wait_with_output().unwrap();

    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(remote.get_manifest().await.unwrap().0.refs["refs/heads/new"], tip);
    let copy = tempfile::tempdir().unwrap();
    gitquarry_core::git::init_bare(copy.path(), gitquarry_core::git::ObjectFormat::Sha1)
        .await
        .unwrap();
    gitquarry_core::mirror::sync_bare_repo_from_s3(&remote, copy.path())
        .await
        .expect("the bucket lacks an object a ref names");
    let problems = gitquarry_core::git::fsck_connectivity(copy.path(), std::time::Duration::from_secs(60))
        .await
        .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
}

/// kb #215: a push moving several refs walks once and uploads one pack
/// holding every new object, with each ref update (fast-forward, force
/// push, creation, deletion) still landing in refs.json.
#[tokio::test]
async fn a_push_of_several_refs_uploads_a_single_pack() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let zero = f.zero();
    let input = format!(
        "{base} {child} refs/heads/main\n{base} {unrelated} refs/heads/dev\n\
         {zero} {child} refs/tags/rel\n{base} {zero} refs/tags/v1-old\n{zero} {unrelated} refs/heads/side\n",
        base = f.base,
        child = f.child,
        unrelated = f.unrelated,
    );
    // `v1-old` doesn't exist: the hook refuses it as stale, so seed it first.
    {
        let backend = f.reader_backend();
        let cipher = Arc::new(bootstrap::open_cipher(backend.as_ref(), PASSPHRASE).await.unwrap());
        let remote = Remote::new(backend, format!("repos/{}", f.repo_uid), cipher);
        let (mut manifest, etag) = remote.get_manifest().await.unwrap();
        manifest.refs.insert("refs/tags/v1-old".to_string(), f.base.clone());
        let _ = remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        git(&f.git_dir, &["update-ref", "refs/tags/v1-old", &f.base], "");
    }

    f.push(Some("alice"), &input).unwrap();

    assert_eq!(f.packs().await.len(), 1, "one pack for the whole push");
    let refs = f.refs().await;
    assert_eq!(refs["refs/heads/main"], f.child);
    assert_eq!(refs["refs/heads/dev"], f.unrelated);
    assert_eq!(refs["refs/heads/side"], f.unrelated);
    assert_eq!(refs["refs/tags/rel"], f.child);
    assert_eq!(refs["refs/tags/v1"], f.base);
    assert!(!refs.contains_key("refs/tags/v1-old"));
}

/// New refs over objects the bucket already has, and deletions, bring no
/// object: no pack at all, not an empty one.
#[tokio::test]
async fn a_push_with_no_new_objects_uploads_no_pack() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let zero = f.zero();
    let input = format!(
        "{zero} {base} refs/heads/copy\n{base} {zero} refs/heads/dev\n",
        base = f.base
    );

    f.push(Some("alice"), &input).unwrap();

    assert!(f.packs().await.is_empty());
    let refs = f.refs().await;
    assert_eq!(refs["refs/heads/copy"], f.base);
    assert!(!refs.contains_key("refs/heads/dev"));
}

/// The existing tips are the walk's exclusions; 2000 of them, each a
/// distinct commit, still leave a push of one new commit to one pack.
#[tokio::test]
async fn a_push_over_two_thousand_existing_refs_lands() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let stream: String = (0..2000)
        .map(|i| format!("commit refs/tags/t{i}\ncommitter t <t@example.com> 0 +0000\ndata <<EOT\nc{i}\nEOT\n\n"))
        .collect();
    git(&f.git_dir, &["fast-import", "--quiet"], &stream);
    let tags = git(
        &f.git_dir,
        &["for-each-ref", "--format=%(refname) %(objectname)", "refs/tags/"],
        "",
    );
    {
        let backend = f.reader_backend();
        let cipher = Arc::new(bootstrap::open_cipher(backend.as_ref(), PASSPHRASE).await.unwrap());
        let remote = Remote::new(backend, format!("repos/{}", f.repo_uid), cipher);
        let (mut manifest, etag) = remote.get_manifest().await.unwrap();
        for line in tags.lines() {
            let (name, sha) = line.split_once(' ').unwrap();
            manifest.refs.insert(name.to_string(), sha.to_string());
        }
        assert_eq!(manifest.refs.len(), 3 + 2000);
        let _ = remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
    }

    f.push(Some("alice"), &format!("{} {} refs/heads/dev\n", f.base, f.child))
        .unwrap();

    assert_eq!(f.packs().await.len(), 1);
    let refs = f.refs().await;
    assert_eq!(refs.len(), 3 + 2000);
    assert_eq!(refs["refs/heads/dev"], f.child);
}

/// Read as a default config it would drop every protection, and the push's
/// own bookkeeping would then store that default.
#[tokio::test]
async fn a_push_to_a_repo_that_lost_its_config_is_refused() {
    let f = Fixture::new("sha1", Owner::Alice).await;
    let config = format!("repos/{}/.conf/config.json", f.repo_uid);
    let _ = f.reader_backend().delete(&config).await.unwrap();
    for (new, name) in [(&f.unrelated, "refs/heads/main"), (&f.child, "refs/heads/dev")] {
        let input = format!("{} {new} {name}\n", f.base);
        f.assert_rejected(Some("alice"), &input, "the repo has no config").await;
    }
    assert!(f.reader_backend().get(&config).await.unwrap().1.is_none());
}

/// A `reference-transaction` hook in the mirror that says it got there and
/// waits, which stops the hook under test after it read `refs.json` and
/// before it writes it: `meanwhile` is what another host does in between.
async fn push_while(
    f: &Fixture,
    input: &str,
    meanwhile: impl FnOnce(&mut Manifest),
) -> (std::process::Output, Manifest) {
    use std::os::unix::fs::PermissionsExt;
    let (reached, go) = (f.dir.path().join("reached"), f.dir.path().join("go"));
    let hook = f.git_dir.join("hooks/reference-transaction");
    std::fs::create_dir_all(f.git_dir.join("hooks")).unwrap();
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\n[ \"$1\" = prepared ] || exit 0\n: > '{}'\nfor i in $(seq 300); do [ -e '{}' ] && exit 0; sleep 0.1; done\nexit 1\n",
            reached.display(),
            go.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();

    let child = f.spawn_hook(Some("alice"), input);
    for _ in 0..300 {
        if reached.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(reached.exists(), "the hook never asked git about the refs");
    let backend = f.reader_backend();
    let cipher = Arc::new(bootstrap::open_cipher(backend.as_ref(), PASSPHRASE).await.unwrap());
    let remote = Remote::new(backend, format!("repos/{}", f.repo_uid), cipher);
    let (mut manifest, etag) = remote.get_manifest().await.unwrap();
    meanwhile(&mut manifest);
    let _ = remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
    std::fs::write(&go, "").unwrap();
    let out = child.wait_with_output().unwrap();
    (out, remote.get_manifest().await.unwrap().0)
}

#[tokio::test]
async fn a_ref_another_host_deletes_during_a_push_stays_deleted() {
    let f = Fixture::with_engine("sha1", Owner::Alice, "files").await;
    let input = format!("{} {} refs/heads/new\n", f.zero(), f.child);

    let (out, manifest) = push_while(&f, &input, |m| {
        m.refs.remove("refs/heads/dev");
    })
    .await;

    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(manifest.refs["refs/heads/new"], f.child);
    assert!(!manifest.refs.contains_key("refs/heads/dev"), "the delete was undone");
}

#[tokio::test]
async fn a_push_that_no_longer_fits_what_another_host_did_meanwhile_is_refused() {
    let f = Fixture::with_engine("sha1", Owner::Alice, "files").await;
    let (base, zero) = (f.base.clone(), f.zero());
    let (out, manifest) = push_while(&f, &format!("{zero} {} refs/heads/new\n", f.child), |m| {
        m.refs.insert("refs/heads/new/nested".to_string(), base);
    })
    .await;
    assert!(!out.status.success());
    assert!(!manifest.refs.contains_key("refs/heads/new"));

    let f = Fixture::with_engine("sha1", Owner::Alice, "files").await;
    let (out, manifest) = push_while(&f, &format!("{} {zero} refs/heads/dev\n", f.base), |m| {
        m.head = Some("refs/heads/dev".to_string());
    })
    .await;
    assert!(!out.status.success());
    assert_eq!(manifest.head.as_deref(), Some("refs/heads/dev"));
    assert!(manifest.refs.contains_key("refs/heads/dev"));
}
