//! Versions that moved the served mirror before the manifest left refs in it
//! that the bucket never got, which only that mirror can still tell from refs
//! deleted here. The real binary keeps them: a command that writes to the repo
//! before it does, and the server when it starts.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::settings;
use gitquarry_mirror_external::access::ExternalMirror;
use gitquarry_mirror_external::deletion::{PendingStatus, list_pending};
use gitquarry_mirror_external::domain;
use gitquarry_test_support::module_process::free_port;
use gitquarry_test_support::{Work, ctx, git, user};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASSPHRASE: &str = "hunter2";
const REPO: &str = "alice/proj";
const LOST: &str = "refs/heads/lost";

/// Deriving the key takes a debug build seconds, and minutes on a busy machine.
const STARTUP: Duration = Duration::from_secs(300);

struct Lab {
    dir: tempfile::TempDir,
    config: PathBuf,
    mirror_id: String,
    /// What the served mirror has at [`LOST`] and the bucket doesn't.
    unsaved: String,
}

impl Lab {
    /// `alice/proj` in two packs, with the branches `main` and `old`.
    async fn new() -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gitquarry.toml");
        gitquarry_test_support::private_file::write_private(
            &config,
            format!(
                "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
                dir.path().join("bucket").to_string_lossy()
            ),
        )
        .unwrap();
        let mut lab = Lab {
            dir,
            config,
            mirror_id: String::new(),
            unsaved: String::new(),
        };
        let ctx = lab.ctx().await;
        user(&ctx, "root", true).await;
        let repo = gitquarry_test_support::repo(&ctx, REPO).await;
        let work = Work::new().await;
        work.commit(&[("f.txt", "one\n")], "one").await;
        work.push(&repo, "refs/heads/main").await;
        git(work.path(), &["branch", "old"]).await;
        work.commit(&[("f.txt", "two\n")], "two").await;
        work.push(&repo, "refs/heads/main").await;
        assert!(repo.remote.list_pack_names().await.unwrap().len() >= 2);

        let served = ctx.open_mirror(&repo).await.unwrap();
        lab.unsaved = work.commit(&[("f.txt", "pulled\n")], "pulled").await;
        let from = work.path().to_string_lossy();
        git(
            &served.path,
            &["fetch", "-q", "--no-tags", &from, &format!("HEAD:{LOST}")],
        )
        .await;
        drop(served);
        let (mut stored, etag) = settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
            .await
            .unwrap();
        stored.mirror_extra_hosts.push("example.invalid".to_string());
        let _ = settings::put_settings(ctx.backend().as_ref(), &stored, etag.as_deref(), &ctx.cipher)
            .await
            .unwrap();
        let mirror = domain::create(
            &ctx,
            &repo.uid,
            ExternalMirror {
                // Never reached: what is kept can't depend on the forge.
                remote_url: "https://example.invalid/acme/demo.git".to_string(),
                token: gitquarry_mirror_external::publish::MirrorToken::new("t".to_string()),
                enabled: false,
                label: "forge".to_string(),
                last_synced: BTreeMap::from([(LOST.to_string(), lab.unsaved.clone())]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        lab.mirror_id = mirror.id;
        lab
    }

    fn served(&self) -> PathBuf {
        self.dir.path().join("mirrors")
    }

    /// Another instance over the bucket, on the files the binary uses.
    async fn ctx(&self) -> AppContext {
        let base = ctx(self.dir.path());
        let backend = gitquarry_test_support::files_backend(&self.dir.path().join("bucket"));
        let cipher = bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
            .await
            .unwrap();
        AppContext {
            cipher: Arc::new(cipher),
            backend,
            ..base
        }
    }

    fn binary(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gitquarry"));
        command
            .env("GITQUARRY_CONFIG", &self.config)
            .env_remove("GITQUARRY_MIRRORS_DIR");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        let out = self
            .binary()
            .args(args)
            .env("GITQUARRY_MIRRORS_DIR", self.served())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out
    }

    async fn uid(&self) -> String {
        let ctx = self.ctx().await;
        ctx.resolve_repo(REPO).await.unwrap().unwrap().uid.to_string()
    }

    async fn stored_refs(&self) -> BTreeMap<String, String> {
        let ctx = self.ctx().await;
        let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
        repo.remote.get_manifest().await.unwrap().0.refs
    }

    /// Makes a repo on disk the mirror's forge, which only the stored record
    /// can name: the settings take none but https.
    async fn point_at(&self, forge: &Path) {
        let ctx = self.ctx().await;
        let uid = gitquarry_core::storage::uid::Uid::from(self.uid().await);
        let (stored, etag) = domain::get(&ctx, &uid, &self.mirror_id).await.unwrap().unwrap();
        let _ = s3db::Collection::new_owned(format!("repos/{uid}/mirrors"))
            .put(
                ctx.backend().as_ref(),
                &ctx.cipher,
                &self.mirror_id,
                &ExternalMirror {
                    remote_url: forge.to_string_lossy().into_owned(),
                    ..stored
                },
                Some(etag.as_str()),
            )
            .await
            .unwrap();
    }

    /// The sha of each record that can bring [`LOST`] back.
    async fn kept(&self, ctx: &AppContext, repo: &ResolvedRepo) -> Vec<String> {
        list_pending(ctx, &repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.status == PendingStatus::Applied && r.ref_name == LOST)
            .map(|r| r.expected_sha)
            .collect()
    }

    async fn assert_kept(&self) {
        let ctx = self.ctx().await;
        let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
        assert_eq!(self.kept(&ctx, &repo).await, std::slice::from_ref(&self.unsaved));
        let (mirror, _) = domain::get(&ctx, &repo.uid, &self.mirror_id).await.unwrap().unwrap();
        assert_eq!(
            mirror.last_synced.get(LOST),
            None,
            "the next sync would take it for deleted here"
        );
    }
}

#[tokio::test]
async fn changing_the_default_branch_from_a_command_keeps_refs_never_stored() {
    let lab = Lab::new().await;
    lab.run(&["repo", "set", REPO, "default-branch", "old"]);
    lab.assert_kept().await;
}

#[tokio::test]
async fn a_repack_keeps_refs_never_stored_and_their_commits() {
    let lab = Lab::new().await;
    lab.run(&["repack", REPO, "--apply"]);
    lab.assert_kept().await;

    let fresh = AppContext {
        mirrors_root: lab.dir.path().join("fresh"),
        ..lab.ctx().await
    };
    let repo = fresh.resolve_repo(REPO).await.unwrap().unwrap();
    let mirror = fresh.open_mirror(&repo).await.unwrap();
    assert!(
        gitquarry_core::git::objects_complete(&mirror.path, &lab.unsaved)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_command_finds_the_mirrors_directory_of_the_settings() {
    let lab = Lab::new().await;
    {
        let ctx = lab.ctx().await;
        let (mut stored, etag) = settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
            .await
            .unwrap();
        stored.mirrors_dir = Some(lab.served().to_string_lossy().into_owned());
        let _ = settings::put_settings(ctx.backend().as_ref(), &stored, etag.as_deref(), &ctx.cipher)
            .await
            .unwrap();
    }
    let out = lab
        .binary()
        .args(["repo", "set", REPO, "default-branch", "old"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    lab.assert_kept().await;
}

#[tokio::test]
async fn a_sync_from_a_command_keeps_refs_never_stored() {
    let lab = Lab::new().await;
    let out = lab
        .binary()
        .args(["mirror", "sync", "--repo", REPO, "--mirror", &lab.mirror_id])
        .env("GITQUARRY_MIRRORS_DIR", lab.served())
        .output()
        .unwrap();
    assert!(!out.status.success(), "the forge doesn't exist");
    lab.assert_kept().await;
}

/// The forge has the branch at a commit of its own, and overwrites the one here.
#[tokio::test]
async fn a_force_from_a_command_keeps_refs_never_stored() {
    let lab = Lab::new().await;
    let old = "refs/heads/old";
    let uid = lab.uid().await;
    let forge = lab.dir.path().join("forge.git");
    git(
        lab.dir.path(),
        &[
            "clone",
            "-q",
            "--bare",
            &lab.served().join(&uid).to_string_lossy(),
            "forge.git",
        ],
    )
    .await;
    let theirs = git(&forge, &["commit-tree", "-m", "theirs", &format!("{old}^{{tree}}")]).await;
    git(&forge, &["update-ref", old, theirs.trim()]).await;
    lab.point_at(&forge).await;
    let force = [
        ["mirror", "force"].as_slice(),
        &["--repo", REPO, "--mirror", &lab.mirror_id],
        &["--ref", old, "--direction", "local"],
    ]
    .concat();

    lab.run(&force);
    {
        let ctx = lab.ctx().await;
        let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
        assert!(lab.kept(&ctx, &repo).await.is_empty(), "a preview writes nothing");
    }
    lab.run(&[force.as_slice(), &["--apply", "--confirm-ref", old]].concat());

    lab.assert_kept().await;
    let refs = lab.stored_refs().await;
    assert_eq!(refs.get(old).map(String::as_str), Some(theirs.trim()));
}

/// The branch restored here is one that was kept before.
#[tokio::test]
async fn a_restore_from_a_command_keeps_refs_never_stored() {
    let lab = Lab::new().await;
    lab.run(&["repo", "set", REPO, "default-branch", "old"]);
    lab.assert_kept().await;
    let served = {
        let ctx = lab.ctx().await;
        let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
        ctx.open_mirror(&repo).await.unwrap().path.clone()
    };
    let later = git(&served, &["commit-tree", "-m", "later", "refs/heads/main^{tree}"]).await;
    let later = later.trim();
    git(&served, &["update-ref", "refs/heads/later", later]).await;

    lab.run(&[
        "mirror",
        "restore",
        "--repo",
        REPO,
        "--mirror",
        &lab.mirror_id,
        "--ref",
        LOST,
        "--side",
        "local",
        "--apply",
    ]);

    assert_eq!(lab.stored_refs().await.get(LOST), Some(&lab.unsaved));
    let ctx = lab.ctx().await;
    let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let records = list_pending(&ctx, &repo.uid, &lab.mirror_id).await.unwrap();
    assert!(
        records
            .iter()
            .any(|r| r.status == PendingStatus::Applied && r.ref_name == "refs/heads/later" && r.expected_sha == later),
        "{records:?}"
    );
}

/// The ref restored is also one never stored, at another commit: what the
/// preview showed is what comes back.
#[tokio::test]
async fn a_restore_takes_the_record_there_was_before_the_command() {
    let lab = Lab::new().await;
    lab.run(&["repo", "set", REPO, "default-branch", "old"]);
    let served = {
        let ctx = lab.ctx().await;
        let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
        ctx.open_mirror(&repo).await.unwrap().path.clone()
    };
    let later = git(&served, &["commit-tree", "-m", "later", "refs/heads/main^{tree}"]).await;
    git(&served, &["update-ref", LOST, later.trim()]).await;
    let restore = [
        ["mirror", "restore"].as_slice(),
        &["--repo", REPO, "--mirror", &lab.mirror_id],
        &["--ref", LOST, "--side", "local"],
    ]
    .concat();
    let shown = lab.run(&restore);
    assert!(String::from_utf8_lossy(&shown.stdout).contains(&lab.unsaved));

    lab.run(&[restore.as_slice(), &["--apply"]].concat());

    assert_eq!(lab.stored_refs().await.get(LOST), Some(&lab.unsaved));
}

#[tokio::test]
async fn a_dry_run_of_a_repack_writes_nothing() {
    let lab = Lab::new().await;
    lab.run(&["repack", REPO]);
    let ctx = lab.ctx().await;
    let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
    assert!(lab.kept(&ctx, &repo).await.is_empty());
}

#[tokio::test]
async fn the_server_keeps_refs_never_stored_when_it_starts() {
    let lab = Lab::new().await;
    let mut server = lab
        .binary()
        .args(["--web-bind", &format!("127.0.0.1:{}", free_port())])
        .args(["--ssh-bind", &format!("127.0.0.1:{}", free_port())])
        .arg("--mirrors-dir")
        .arg(lab.served())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STARTUP;
    let mut kept = false;
    while !kept && Instant::now() < deadline && server.try_wait().unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(200)).await;
        // A new instance each time: one caches what it read.
        let ctx = lab.ctx().await;
        let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
        kept = !lab.kept(&ctx, &repo).await.is_empty();
    }
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(kept, "nobody pushed, and nothing was kept");
    lab.assert_kept().await;
}
