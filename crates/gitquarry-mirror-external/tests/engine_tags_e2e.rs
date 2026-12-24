//! Tags through the external mirror end to end (#262): lightweight,
//! annotated and signed tags created, moved and deleted on either side, in
//! every direction, with `tag_patterns`, protected tags and the deletion cap.
//!
//! Unlike `engine_tags.rs`, the two sides do not share their objects: a tag
//! created on one side exists there only, so every case also proves that the
//! tag object crosses intact (same sha, so the signature still verifies on
//! the other side), not just that the ref names agree.
//!
//! Signatures come from throwaway keys in a temp dir (SSH through
//! `ssh-keygen`, OpenPGP only when `gpg` is installed) with `HOME` and
//! `GNUPGHOME` pointed at it, so nothing of the developer's is read or
//! written. A signer whose tool is missing is skipped.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_mirror_external::access::{
    ExternalMirror, RefDeletionMode, RefStatusReason, RefSyncStatus, SyncDirection,
};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{SyncReport, SyncTrigger, sync_mirror_once};
use gitquarry_test_support::{Work, ctx, git};
use std::path::{Path, PathBuf};
use tokio::process::Command;

const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "Test Author"),
    ("GIT_AUTHOR_EMAIL", "test@example.com"),
    ("GIT_COMMITTER_NAME", "Test Author"),
    ("GIT_COMMITTER_EMAIL", "test@example.com"),
];

fn tag(name: &str) -> String {
    format!("refs/tags/{name}")
}

/// Throwaway signing identity and the git configuration that uses it.
struct Signer {
    name: &'static str,
    dir: tempfile::TempDir,
    env: Vec<(&'static str, String)>,
    config: Vec<String>,
}

impl Signer {
    async fn ssh() -> Option<Signer> {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or("/tmp".into())).ok()?;
        let key = dir.path().join("key");
        let made = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "test@example.com", "-f"])
            .arg(&key)
            .status()
            .await
            .ok()?;
        if !made.success() {
            return None;
        }
        let public = std::fs::read_to_string(dir.path().join("key.pub")).ok()?;
        let signers = dir.path().join("allowed_signers");
        std::fs::write(&signers, format!("test@example.com {public}")).ok()?;
        let config = vec![
            "gpg.format=ssh".to_string(),
            format!("user.signingkey={}", key.display()),
            format!("gpg.ssh.allowedSignersFile={}", signers.display()),
        ];
        Some(Signer {
            name: "ssh",
            env: vec![("HOME", dir.path().display().to_string())],
            dir,
            config,
        })
    }

    async fn gpg() -> Option<Signer> {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or("/tmp".into())).ok()?;
        let home = dir.path().join("gnupg");
        std::fs::create_dir(&home).ok()?;
        std::fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700)).ok()?;
        let signer = Signer {
            name: "gpg",
            env: vec![
                ("HOME", dir.path().display().to_string()),
                ("GNUPGHOME", home.display().to_string()),
            ],
            dir,
            config: vec![
                "gpg.format=openpgp".to_string(),
                "user.signingkey=test@example.com".to_string(),
            ],
        };
        let made = Command::new("gpg")
            .envs(signer.env.iter().map(|(k, v)| (*k, v)))
            .args(["--batch", "--pinentry-mode", "loopback", "--passphrase", ""])
            .args(["--quick-generate-key", "test@example.com", "ed25519", "sign", "never"])
            .output()
            .await
            .ok()?;
        made.status.success().then_some(signer)
    }

    fn command(&self, dir: &Path) -> Command {
        let mut command = Command::new("git");
        command
            .current_dir(dir)
            .envs(IDENTITY)
            .envs(self.env.iter().map(|(k, v)| (*k, v)))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for entry in &self.config {
            command.args(["-c", entry]);
        }
        command.args(["-c", "tag.gpgsign=false", "-c", "commit.gpgsign=false"]);
        command
    }

    /// A signed annotated tag `name` on `target`; `-f` replaces an existing one.
    async fn sign(&self, dir: &Path, name: &str, target: &str, message: &str) -> String {
        let out = self
            .command(dir)
            .args(["tag", "-f", "-s", "-m", message, name, target])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{} tag -s: {}",
            self.name,
            String::from_utf8_lossy(&out.stderr)
        );
        git(dir, &["rev-parse", &tag(name)]).await
    }

    /// Whether `git verify-tag` accepts the tag object `sha` in `dir`.
    async fn verifies(&self, dir: &Path, sha: &str) -> bool {
        self.command(dir)
            .args(["verify-tag", sha])
            .output()
            .await
            .unwrap()
            .status
            .success()
    }
}

impl Drop for Signer {
    fn drop(&mut self) {
        if self.name == "gpg" {
            // Stops the gpg-agent this signer's key generation started.
            let _ = std::process::Command::new("gpgconf")
                .env("GNUPGHOME", self.dir.path().join("gnupg"))
                .args(["--kill", "gpg-agent"])
                .status();
        }
    }
}

async fn signers() -> Vec<Signer> {
    let mut found = Vec::new();
    found.extend(Signer::ssh().await);
    found.extend(Signer::gpg().await);
    found
}

#[derive(Clone)]
struct Opts {
    direction: SyncDirection,
    move_tags: bool,
    tag_patterns: Vec<&'static str>,
    protected_tags: Vec<&'static str>,
    deletions: RefDeletionMode,
    cap: Option<u32>,
}

impl Opts {
    fn both() -> Opts {
        Opts {
            direction: SyncDirection::Bidirectional,
            move_tags: false,
            tag_patterns: Vec::new(),
            protected_tags: Vec::new(),
            deletions: RefDeletionMode::Off,
            cap: None,
        }
    }

    fn deleting(mut self, cap: u32) -> Opts {
        self.deletions = RefDeletionMode::Auto;
        self.cap = Some(cap);
        self
    }
}

/// A repo and a plain bare repo standing in for the forge, both at `main`
/// and nothing else. `lw` is where local-side objects are made before they
/// are uploaded; `fw` is where forge-side ones are made before they are
/// pushed, so neither side ever holds what only the other created.
struct World {
    _root: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror_id: String,
    lw: Work,
    fw: Work,
    _target_dir: tempfile::TempDir,
    target: PathBuf,
}

impl World {
    async fn new(opts: Opts) -> World {
        let lw = Work::new().await;
        lw.commit(&[("f.txt", "a\n")], "a").await;
        lw.commit(&[("f.txt", "b\n")], "b").await;
        let root = tempfile::tempdir().unwrap();
        let ctx = ctx(root.path());
        let repo = gitquarry_test_support::repo(&ctx, "alice/e2e").await;
        lw.push(&repo, "refs/heads/main").await;
        git(lw.path(), &["checkout", "-q", "--detach"]).await;

        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.git");
        git(
            target_dir.path(),
            &["clone", "-q", "--bare", &lw.path().to_string_lossy(), "target.git"],
        )
        .await;
        let fw = Work::new().await;
        git(fw.path(), &["fetch", "-q", &lw.path().to_string_lossy(), "main"]).await;
        git(fw.path(), &["checkout", "-q", "--detach", "FETCH_HEAD"]).await;

        if !opts.protected_tags.is_empty() {
            let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
            config.protected_tags = opts.protected_tags.iter().map(ToString::to_string).collect();
            gitquarry_core::storage::settings::put_repo_config(
                ctx.backend().as_ref(),
                repo.uid.as_str(),
                &config,
                etag.as_deref(),
                &ctx.cipher,
            )
            .await
            .unwrap();
        }
        let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
            .await
            .unwrap();
        settings.mirror_extra_hosts.push("example.invalid".to_string());
        gitquarry_core::storage::settings::put_settings(
            ctx.backend().as_ref(),
            &settings,
            etag.as_deref(),
            &ctx.cipher,
        )
        .await
        .unwrap();
        let mirror = domain::create(
            &ctx,
            &repo.uid,
            ExternalMirror {
                remote_url: "https://example.invalid/acme/target.git".to_string(),
                token: gitquarry_mirror_external::publish::MirrorToken::new("t".to_string()),
                enabled: true,
                direction: opts.direction,
                label: "target".to_string(),
                move_tags: opts.move_tags,
                tag_patterns: opts.tag_patterns.iter().map(ToString::to_string).collect(),
                deletions: opts.deletions,
                max_deletions_per_run: opts.cap,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        World {
            _root: root,
            ctx,
            repo,
            mirror_id: mirror.id,
            lw,
            fw,
            _target_dir: target_dir,
            target,
        }
    }

    async fn sync(&self) -> SyncReport {
        let mut mirror = self.stored().await;
        mirror.remote_url = self.target.to_string_lossy().to_string();
        let report = sync_mirror_once(&self.ctx, &self.repo, &mirror, SyncTrigger::Sweep)
            .await
            .unwrap();
        assert_eq!(report.errors, [], "{report:?}");
        report
    }

    async fn stored(&self) -> ExternalMirror {
        domain::get(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .unwrap()
            .0
    }

    async fn edit_mirror(&self, edit: impl FnOnce(&mut ExternalMirror)) {
        let (mut mirror, etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .unwrap();
        edit(&mut mirror);
        domain::update(&self.ctx, &self.repo.uid, &mirror, &etag).await.unwrap();
    }

    async fn state(&self, name: &str) -> (Option<RefSyncStatus>, Option<RefStatusReason>) {
        let stored = self.stored().await;
        (
            stored.ref_status.get(name).cloned(),
            stored.ref_status_reasons.get(name).copied(),
        )
    }

    /// The tag `name` as the repo's manifest has it.
    async fn local(&self, name: &str) -> Option<String> {
        let (manifest, _) = self.repo.remote.get_manifest().await.unwrap();
        manifest.refs.get(&tag(name)).cloned()
    }

    async fn remote(&self, name: &str) -> Option<String> {
        gitquarry_mirror_external::git_remote::list_refs_with_sha(&self.target)
            .await
            .unwrap()
            .remove(&tag(name))
    }

    /// Makes the tag `name` of `lw` (already created there) the repo's own:
    /// objects uploaded, then the ref written to the manifest.
    async fn publish(&self, name: &str) {
        let sha = git(self.lw.path(), &["rev-parse", &tag(name)]).await;
        let packs = tempfile::tempdir().unwrap();
        if let Some(pack) = gitquarry_core::git::pack_all_objects(
            &self.lw.git_dir(),
            packs.path(),
            gitquarry_core::git::PeerFetchLimits::default().max_memory_bytes,
        )
        .await
        .unwrap()
        {
            self.repo
                .remote
                .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
                .await
                .unwrap();
        }
        self.set_local(name, Some(sha)).await;
    }

    async fn set_local(&self, name: &str, sha: Option<String>) {
        let (mut manifest, etag) = self.repo.remote.get_manifest().await.unwrap();
        match sha {
            Some(sha) => manifest.refs.insert(tag(name), sha),
            None => manifest.refs.remove(&tag(name)),
        };
        self.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
    }

    /// Deletes the tag here, the way a user's push would.
    async fn delete_local(&self, name: &str) {
        self.set_local(name, None).await;
    }

    /// Pushes the tag `name` of `fw` to the forge, replacing what it had.
    async fn publish_forge(&self, name: &str) {
        let spec = format!("{0}:{0}", tag(name));
        git(
            self.fw.path(),
            &["push", "-q", "--force", &self.target.to_string_lossy(), &spec],
        )
        .await;
    }

    async fn delete_forge(&self, name: &str) {
        git(&self.target, &["update-ref", "-d", &tag(name)]).await;
    }

    /// A commit only `lw` has.
    async fn local_commit(&self, message: &str) -> String {
        self.lw.commit(&[("g.txt", message)], message).await
    }

    /// A commit only `fw` has.
    async fn forge_commit(&self, message: &str) -> String {
        self.fw.commit(&[("h.txt", message)], message).await
    }

    async fn local_bare_path(&self) -> PathBuf {
        self.ctx.open_mirror(&self.repo).await.unwrap().path.clone()
    }
}

/// `sha`'s object type in `dir`.
async fn kind(dir: &Path, sha: &str) -> String {
    git(dir, &["cat-file", "-t", sha]).await
}

/// Lightweight, annotated and signed tags on a commit the forge has never
/// seen reach it with the same object ids, and the signature still verifies
/// there. The unsigned tag must not verify, or the check proves nothing.
#[tokio::test]
async fn tags_of_every_kind_created_here_reach_the_forge_intact() {
    for signer in signers().await {
        let w = World::new(Opts::both()).await;
        let c = w.local_commit("c").await;
        git(w.lw.path(), &["tag", "light", &c]).await;
        git(w.lw.path(), &["tag", "-a", "-m", "annotated", "ann", &c]).await;
        let signed = signer.sign(w.lw.path(), "signed", &c, "signed").await;
        let ann = git(w.lw.path(), &["rev-parse", &tag("ann")]).await;
        for name in ["light", "ann", "signed"] {
            w.publish(name).await;
        }

        let report = w.sync().await;

        assert_eq!((report.pushed, report.pulled), (3, 0), "{}", signer.name);
        assert_eq!(w.remote("light").await.as_ref(), Some(&c));
        assert_eq!(w.remote("ann").await.as_ref(), Some(&ann));
        assert_eq!(w.remote("signed").await.as_ref(), Some(&signed));
        assert_eq!(kind(&w.target, &c).await, "commit");
        assert_eq!(kind(&w.target, &ann).await, "tag");
        assert!(signer.verifies(&w.target, &signed).await, "{}", signer.name);
        assert!(!signer.verifies(&w.target, &ann).await, "{}", signer.name);
        let stored = w.stored().await;
        for (name, sha) in [("light", &c), ("ann", &ann), ("signed", &signed)] {
            assert_eq!(stored.last_synced.get(&tag(name)), Some(sha), "{name}");
            assert_eq!(w.state(&tag(name)).await.0, Some(RefSyncStatus::InSync), "{name}");
        }

        let again = w.sync().await;
        assert_eq!((again.pushed, again.pulled, again.diverged.len()), (0, 0, 0));
    }
}

/// The same from the other side: the pulled tag object is in the repo's
/// bucket, not only named in the manifest, so a bare copy rebuilt from S3
/// still reads it and verifies its signature.
#[tokio::test]
async fn tags_of_every_kind_created_on_the_forge_reach_the_repo_intact() {
    for signer in signers().await {
        let w = World::new(Opts::both()).await;
        let c = w.forge_commit("c").await;
        git(w.fw.path(), &["tag", "light", &c]).await;
        git(w.fw.path(), &["tag", "-a", "-m", "annotated", "ann", &c]).await;
        let signed = signer.sign(w.fw.path(), "signed", &c, "signed").await;
        let ann = git(w.fw.path(), &["rev-parse", &tag("ann")]).await;
        for name in ["light", "ann", "signed"] {
            w.publish_forge(name).await;
        }

        let report = w.sync().await;

        assert_eq!((report.pushed, report.pulled), (0, 3), "{}", signer.name);
        assert_eq!(w.local("light").await.as_ref(), Some(&c));
        assert_eq!(w.local("ann").await.as_ref(), Some(&ann));
        assert_eq!(w.local("signed").await.as_ref(), Some(&signed));
        let bare = w.local_bare_path().await;
        assert_eq!(kind(&bare, &c).await, "commit");
        assert_eq!(kind(&bare, &ann).await, "tag");
        assert!(signer.verifies(&bare, &signed).await, "{}", signer.name);
        assert!(!signer.verifies(&bare, &ann).await, "{}", signer.name);

        let again = w.sync().await;
        assert_eq!((again.pushed, again.pulled, again.diverged.len()), (0, 0, 0));
    }
}

/// Both sides create tags between two runs, one run crosses them, then each
/// side deletes a different one and the deletions cross too, leaving the
/// untouched signed tag exactly as it was created.
#[tokio::test]
async fn tags_created_and_deleted_on_both_sides_converge() {
    let Some(signer) = Signer::ssh().await else { return };
    let w = World::new(Opts::both().deleting(5)).await;
    let lc = w.local_commit("lc").await;
    let fc = w.forge_commit("fc").await;
    let from_local = signer.sign(w.lw.path(), "from-local", &lc, "local").await;
    git(w.lw.path(), &["tag", "-a", "-m", "m", "ann-local", &lc]).await;
    let from_forge = signer.sign(w.fw.path(), "from-forge", &fc, "forge").await;
    git(w.fw.path(), &["tag", "-a", "-m", "m", "ann-forge", &fc]).await;
    for name in ["from-local", "ann-local"] {
        w.publish(name).await;
    }
    for name in ["from-forge", "ann-forge"] {
        w.publish_forge(name).await;
    }

    let report = w.sync().await;

    assert_eq!((report.pushed, report.pulled), (2, 2));
    for name in ["from-local", "ann-local", "from-forge", "ann-forge"] {
        let (here, there) = (w.local(name).await, w.remote(name).await);
        assert!(here.is_some() && here == there, "{name}: {here:?} {there:?}");
    }
    assert_eq!(w.remote("from-local").await.as_ref(), Some(&from_local));
    assert_eq!(w.local("from-forge").await.as_ref(), Some(&from_forge));
    assert!(signer.verifies(&w.target, &from_local).await);
    assert!(signer.verifies(&w.local_bare_path().await, &from_forge).await);

    w.delete_local("ann-local").await;
    w.delete_forge("ann-forge").await;
    let report = w.sync().await;

    let mut applied = report.deletions_applied.clone();
    applied.sort();
    assert_eq!(applied, [tag("ann-forge"), tag("ann-local")]);
    for name in ["ann-local", "ann-forge"] {
        assert_eq!((w.local(name).await, w.remote(name).await), (None, None), "{name}");
    }
    assert_eq!(w.local("from-local").await.as_ref(), Some(&from_local));
    assert_eq!(w.remote("from-forge").await.as_ref(), Some(&from_forge));
    assert!(signer.verifies(&w.target, &from_forge).await);
}

/// With `move_tags` on, a tag re-signed here (new object, same commit) and
/// then moved to another commit on the forge follows each time, objects and
/// all.
#[tokio::test]
async fn a_signed_tag_moved_on_either_side_is_followed_with_its_new_object() {
    for signer in signers().await {
        let mut opts = Opts::both();
        opts.move_tags = true;
        let w = World::new(opts).await;
        let c = w.local_commit("c").await;
        let first = signer.sign(w.lw.path(), "rel", &c, "first").await;
        w.publish("rel").await;
        w.sync().await;
        assert_eq!(w.remote("rel").await.as_ref(), Some(&first));

        let second = signer.sign(w.lw.path(), "rel", &c, "second").await;
        assert_ne!(first, second);
        w.publish("rel").await;
        let report = w.sync().await;

        assert_eq!((report.pushed, report.pulled), (1, 0), "{}", signer.name);
        assert_eq!(w.remote("rel").await.as_ref(), Some(&second));
        assert!(signer.verifies(&w.target, &second).await, "{}", signer.name);
        assert_eq!(w.stored().await.last_synced.get(&tag("rel")), Some(&second));

        // The forge's own commit chain: the new target is unknown here.
        let fc = w.forge_commit("fc").await;
        let third = signer.sign(w.fw.path(), "rel", &fc, "third").await;
        w.publish_forge("rel").await;
        let report = w.sync().await;

        assert_eq!((report.pushed, report.pulled), (0, 1), "{}", signer.name);
        assert_eq!(w.local("rel").await.as_ref(), Some(&third));
        let bare = w.local_bare_path().await;
        assert_eq!(kind(&bare, &fc).await, "commit");
        assert!(signer.verifies(&bare, &third).await, "{}", signer.name);
        assert_eq!(w.state(&tag("rel")).await, (Some(RefSyncStatus::InSync), None));
    }
}

/// `tag_patterns` bound every direction and the deletions too: a tag outside
/// them is neither pushed, nor pulled, nor deleted on the other side, even
/// when it is gone from one side and was synced while the patterns were wider.
#[tokio::test]
async fn tag_patterns_bound_pushes_pulls_and_deletions() {
    let Some(signer) = Signer::ssh().await else { return };
    let mut opts = Opts::both().deleting(5);
    opts.tag_patterns = vec!["v*"];
    let w = World::new(opts).await;
    let lc = w.local_commit("lc").await;
    let fc = w.forge_commit("fc").await;
    let v_local = signer.sign(w.lw.path(), "v-local", &lc, "m").await;
    git(w.lw.path(), &["tag", "-a", "-m", "m", "nightly-local", &lc]).await;
    let v_forge = signer.sign(w.fw.path(), "v-forge", &fc, "m").await;
    git(w.fw.path(), &["tag", "-a", "-m", "m", "nightly-forge", &fc]).await;
    for name in ["v-local", "nightly-local"] {
        w.publish(name).await;
    }
    for name in ["v-forge", "nightly-forge"] {
        w.publish_forge(name).await;
    }

    let report = w.sync().await;

    assert_eq!((report.pushed, report.pulled), (1, 1));
    assert_eq!(w.remote("v-local").await.as_ref(), Some(&v_local));
    assert_eq!(w.local("v-forge").await.as_ref(), Some(&v_forge));
    assert_eq!(w.remote("nightly-local").await, None);
    assert_eq!(w.local("nightly-forge").await, None);

    // Widened, the nightlies cross; narrowed again, they are out of scope.
    w.edit_mirror(|m| m.tag_patterns.clear()).await;
    let report = w.sync().await;
    assert_eq!((report.pushed, report.pulled), (1, 1));
    assert!(w.remote("nightly-local").await.is_some() && w.local("nightly-forge").await.is_some());
    w.edit_mirror(|m| m.tag_patterns = ["v*".to_string()].into()).await;

    w.delete_forge("nightly-local").await;
    w.delete_local("nightly-forge").await;
    w.delete_forge("v-local").await;
    let report = w.sync().await;

    assert_eq!(report.deletions_applied, [tag("v-local")]);
    assert!(report.deleted.is_empty(), "{report:?}");
    assert_eq!(w.local("v-local").await, None);
    assert!(w.local("nightly-local").await.is_some(), "kept: out of scope");
    assert!(w.remote("nightly-forge").await.is_some(), "kept: out of scope");
    assert_eq!(w.local("v-forge").await.as_ref(), Some(&v_forge));
}

/// A protected tag may be created from either side and nothing else: it is
/// never moved, never deleted by a mirror, while an unprotected tag next to
/// it follows the same changes.
#[tokio::test]
async fn protected_tags_are_created_by_the_mirror_but_never_moved_or_deleted() {
    let Some(signer) = Signer::ssh().await else { return };
    let mut opts = Opts::both().deleting(5);
    opts.move_tags = true;
    opts.protected_tags = vec!["rel", "pin"];
    let w = World::new(opts).await;
    let lc = w.local_commit("lc").await;
    let fc = w.forge_commit("fc").await;
    let rel = signer.sign(w.fw.path(), "rel", &fc, "rel").await;
    let pin = signer.sign(w.lw.path(), "pin", &lc, "pin").await;
    signer.sign(w.lw.path(), "free", &lc, "free").await;
    w.publish_forge("rel").await;
    for name in ["pin", "free"] {
        w.publish(name).await;
    }

    let report = w.sync().await;

    assert_eq!((report.pushed, report.pulled), (2, 1));
    assert_eq!(w.local("rel").await.as_ref(), Some(&rel));
    assert_eq!(w.remote("pin").await.as_ref(), Some(&pin));
    assert!(signer.verifies(&w.local_bare_path().await, &rel).await);
    assert!(signer.verifies(&w.target, &pin).await);

    // Re-signed here: `rel` is protected, `free` is not.
    let rel_again = signer.sign(w.lw.path(), "rel", &lc, "again").await;
    w.publish("rel").await;
    w.delete_forge("pin").await;
    w.delete_local("free").await;
    let report = w.sync().await;

    assert_eq!(report.pushed, 0, "{report:?}");
    assert_eq!(report.diverged, [tag("rel")]);
    assert_eq!(w.state(&tag("rel")).await.1, Some(RefStatusReason::TagMoved));
    assert_eq!(w.local("rel").await.as_ref(), Some(&rel_again));
    assert_eq!(w.remote("rel").await.as_ref(), Some(&rel));
    assert_eq!(report.deletions_applied, [tag("free")], "{report:?}");
    assert_eq!(w.remote("free").await, None);
    assert_eq!(w.local("pin").await.as_ref(), Some(&pin), "protected: not deleted here");
    assert_eq!(w.remote("pin").await, None);
    assert_eq!(w.state(&tag("pin")).await.1, Some(RefStatusReason::Protected));
}

/// More tag deletions than the per-run cap are all held back on either side
/// and tags keep their objects; as many as the cap go through; raising the
/// cap lets the held-back ones go in the next run.
#[tokio::test]
async fn the_deletion_cap_holds_back_tag_deletions_in_both_directions() {
    let Some(signer) = Signer::ssh().await else { return };
    let w = World::new(Opts::both().deleting(2)).await;
    let lc = w.local_commit("lc").await;
    let fc = w.forge_commit("fc").await;
    let mut kept = Vec::new();
    for name in ["t1", "t2", "t3"] {
        kept.push(signer.sign(w.lw.path(), name, &lc, name).await);
        w.publish(name).await;
    }
    let mut from_forge = Vec::new();
    for name in ["f1", "f2", "f3"] {
        from_forge.push(signer.sign(w.fw.path(), name, &fc, name).await);
        w.publish_forge(name).await;
    }
    let report = w.sync().await;
    assert_eq!((report.pushed, report.pulled), (3, 3));

    // The forge loses three tags: over the cap, nothing is deleted here.
    for name in ["t1", "t2", "t3"] {
        w.delete_forge(name).await;
    }
    let report = w.sync().await;

    assert!(report.deletions_applied.is_empty(), "{report:?}");
    assert!(
        report
            .deletions_blocked
            .as_deref()
            .is_some_and(|b| b.contains("cap of 2"))
    );
    for (name, sha) in ["t1", "t2", "t3"].into_iter().zip(&kept) {
        assert_eq!(w.local(name).await.as_ref(), Some(sha), "{name}");
        assert_eq!(
            w.state(&tag(name)).await.1,
            Some(RefStatusReason::DeletionCapped),
            "{name}"
        );
    }

    w.edit_mirror(|m| m.max_deletions_per_run = Some(3)).await;
    let report = w.sync().await;
    assert_eq!(report.deletions_applied.len(), 3, "{report:?}");
    for name in ["t1", "t2", "t3"] {
        assert_eq!(w.local(name).await, None, "{name}");
    }

    // Here three are deleted too, with the cap back at 2: nothing goes.
    w.edit_mirror(|m| m.max_deletions_per_run = Some(2)).await;
    for name in ["f1", "f2", "f3"] {
        w.delete_local(name).await;
    }
    let report = w.sync().await;
    assert!(report.deletions_applied.is_empty(), "{report:?}");
    for (name, sha) in ["f1", "f2", "f3"].into_iter().zip(&from_forge) {
        assert_eq!(w.remote(name).await.as_ref(), Some(sha), "{name}");
    }

    // Exactly the cap: both go, the third waits for another run.
    w.set_local("f3", Some(from_forge[2].clone())).await;
    let report = w.sync().await;
    assert_eq!(report.deletions_applied.len(), 2, "{report:?}");
    assert_eq!((w.remote("f1").await, w.remote("f2").await), (None, None));
    assert_eq!(w.remote("f3").await.as_ref(), Some(&from_forge[2]));
    assert!(signer.verifies(&w.target, &from_forge[2]).await);
}
