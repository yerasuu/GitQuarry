//! git plumbing exclusive to external-mirror sync (push/fetch/ls-remote
//! against a non-gitquarry forge, plus URL redaction) — moved verbatim out
//! of `gitquarry-core::git` (see `docs/external-mirror-concept.md`
//! Phase 1's audit: zero callers anywhere else in the workspace). Shared
//! kernel git primitives this engine still needs (`is_ancestor`,
//! `scratch_dir`, `pack_objects_for_push`, `update_ref`) stay in
//! `gitquarry_core::git` instead — this module only owns its own tiny
//! `run`/`run_text` wrapper because those four don't need it duplicated.

use anyhow::{Context, Result, bail};
use gitquarry_core::git::KillGroup;
use gitquarry_core::git::process_memory::{self, Held};
use gitquarry_core::git::remote_output::{RemoteFlood, read_stderr, read_stdout};
use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::process::Command;

/// Hard bound on one `git` call against an external forge. Nothing here is
/// interactive, and every one of these runs while the repo's own lock is
/// held (`AppContext::open_mirror`), so a forge that accepts the connection
/// and then stalls forever would otherwise pin that lock — and with it
/// every clone/push of the repo — for as long as the process lives.
const GIT_OP_TIMEOUT: Duration = Duration::from_secs(300);

/// Narrows `cmd`, built by [`gitquarry_config::child_command`], to what a git
/// this crate runs may see (§4), on the served mirror as well: no user or
/// system git config, so only the flags and `GIT_DIR` the caller sets next
/// configure it, plus the proxy and TLS-trust settings of [`gitquarry_config::NETWORK_ENV`], without
/// which an instance behind a proxy or with a private CA can't fetch at all.
/// Nothing here or in the callers logs an environment value, since a proxy URL
/// can carry the operator's credentials. The server account's own config could
/// send git to an address nobody checked (`url.<base>.insteadOf`), through
/// another proxy, or name hooks to run (`core.hooksPath`).
///
/// `GIT_CONFIG_NOSYSTEM`/`GIT_CONFIG_GLOBAL`:
/// [git-config](https://git-scm.com/docs/git-config#Documentation/git-config.txt-GITCONFIGNOSYSTEM).
/// HOME is still set, to a directory with nothing in it, because git expands
/// `~` and looks for XDG config under it.
///
/// # Errors
/// When the empty HOME can't be created.
pub(crate) fn isolate(cmd: &mut std::process::Command) -> Result<()> {
    static EMPTY_HOME: OnceLock<tempfile::TempDir> = OnceLock::new();
    let home = match EMPTY_HOME.get() {
        Some(home) => home,
        None => {
            let made = gitquarry_core::git::scratch_dir(&std::env::temp_dir())?;
            EMPTY_HOME.get_or_init(|| made)
        }
    };
    cmd.env("HOME", home.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        // Besides `credential.interactive=false`: without this a forge that
        // rejects the token can leave git waiting on a terminal that isn't
        // there, burning the whole `GIT_OP_TIMEOUT` every tick.
        .env("GIT_TERMINAL_PROMPT", "0");
    gitquarry_config::inherit(cmd, &gitquarry_config::NETWORK_ENV);
    Ok(())
}

async fn run(git_dir: Option<&Path>, args: &[&OsStr]) -> Result<Vec<u8>> {
    let mut cmd = Command::from(gitquarry_config::child_command("git"));
    isolate(cmd.as_std_mut())?;
    if let Some(dir) = git_dir {
        cmd.env("GIT_DIR", dir);
    }
    cmd.args(args);
    // Without this a dropped future (the pre-serve sync's own timeout, a
    // cancelled request) leaves the child running detached — still writing
    // into the bare repo after the repo lock the caller held is already
    // gone, racing whoever takes it next.
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(GIT_OP_TIMEOUT, cmd.output())
        .await
        .map_err(|_elapsed| anyhow::anyhow!("git {} timed out after {GIT_OP_TIMEOUT:?}", describe(args)))?
        .with_context(|| format!("couldn't run git {}", describe(args)))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            describe(args),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// Env var the credential helper below reads the token out of. The token
/// must never reach `git`'s argv: `/proc/<pid>/cmdline` is world-readable,
/// so every local account on the box could read a mirror's forge token for
/// as long as a sync ran. An environment is readable only by the same uid
/// (and root), which is the actual improvement here — the helper *script*
/// still shows up in argv, but it carries no secret.
const TOKEN_ENV: &str = "GITQUARRY_MIRROR_TOKEN";

/// `git` flags that make it answer its own credential prompt from
/// [`TOKEN_ENV`] instead of asking anybody. The empty `credential.helper=`
/// first wipes whatever the system/global config might have configured, so
/// only this one runs.
fn credential_args() -> [&'static OsStr; 8] {
    [
        OsStr::new("-c"),
        OsStr::new("credential.helper="),
        OsStr::new("-c"),
        OsStr::new(
            "credential.helper=!f() { echo username=x-access-token; echo \"password=$GITQUARRY_MIRROR_TOKEN\"; }; f",
        ),
        OsStr::new("-c"),
        OsStr::new("credential.interactive=false"),
        // The host allowlist decides where a mirror may point this server;
        // a redirect would let an allowed host hand that decision to
        // somewhere else after the check passed. git's own default follows
        // the initial request, which is exactly the case that matters here.
        OsStr::new("-c"),
        OsStr::new("http.followRedirects=false"),
    ]
}

/// [`run`] with a forge token attached out of band — see [`TOKEN_ENV`].
/// `url` stays the plain `https://host/owner/repo` the mirror stored, so
/// neither argv nor an error string can leak the credential.
async fn run_authed(git_dir: Option<&Path>, token: &str, args: &[&OsStr], pack_memory: Option<u64>) -> Result<Vec<u8>> {
    run_authed_with(
        Command::from(gitquarry_config::child_command("git")),
        git_dir,
        token,
        args,
        pack_memory,
    )
    .await
}

/// `pack_memory`: most bytes of memory each of git's helpers that work on objects
/// may take (`AppContext::mirror_pack_memory`). Everything in this module that
/// moves objects from or to a remote takes it, and stops the run past it.
async fn run_authed_with(
    mut cmd: Command,
    git_dir: Option<&Path>,
    token: &str,
    args: &[&OsStr],
    pack_memory: Option<u64>,
) -> Result<Vec<u8>> {
    let mut full: Vec<&OsStr> = credential_args().to_vec();
    full.extend_from_slice(args);
    isolate(cmd.as_std_mut())?;
    match git_dir {
        Some(dir) => cmd.env("GIT_DIR", dir),
        // git would look for a repository from the working directory up, and
        // the server may have been started inside a checkout, whose config
        // applies as well.
        None => cmd.current_dir("/"),
    };
    cmd.env(TOKEN_ENV, token);
    cmd.args(&full);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // The group `KillGroup` signals; git's helpers inherit it.
        .process_group(0)
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("couldn't run git {}", describe(args)))?;
    let leader = child.id();
    let mut group = KillGroup::led_by(leader);
    let stdout = child.stdout.take().context("git's stdout is not piped")?;
    let stderr = child.stderr.take().context("git's stderr is not piped")?;
    let output = async {
        let (out, err) = tokio::try_join!(read_stdout(stdout), read_stderr(stderr, |_| {}))?;
        anyhow::Ok((child.wait().await?, out, err))
    };
    let (status, out, err) = tokio::select! {
        output = tokio::time::timeout(GIT_OP_TIMEOUT, output) => output
            .map_err(|_elapsed| anyhow::anyhow!("git {} timed out after {GIT_OP_TIMEOUT:?}", describe(args)))?
            // One message, since callers redact and pass on only the outermost.
            .map_err(|e| anyhow::anyhow!("git {} was stopped: {e:#}", describe(args)))?,
        held = process_memory::remote_run_exceeds(leader, REFS_MAX_MEMORY, pack_memory) => match held {
            Held::Refs => bail!(
                "git {} was stopped: the remote sent more than git can hold in {REFS_MAX_MEMORY} bytes of memory",
                describe(args)
            ),
            Held::Packs => bail!(
                "git {} was stopped: handling its objects took more than the {} bytes of memory \
                 [mirrors] pack_max_memory_mib allows",
                describe(args),
                pack_memory.unwrap_or_default()
            ),
        },
    };
    group.disarm();
    if !status.success() {
        bail!(
            "git {} failed: {}",
            describe(args),
            String::from_utf8_lossy(&err).trim()
        );
    }
    Ok(out)
}

/// Memory each git process that holds a forge's refs may take, over two million
/// of them. A fetch or a push is watched for it (`process_memory`), since what
/// its other processes need grows with the repository; `git ls-remote` handles
/// nothing but refs, so it has it as a limit it can't get past.
const REFS_MAX_MEMORY: u64 = 1024 * 1024 * 1024;

/// `git`, to be given its arguments as usual, under [`REFS_MAX_MEMORY`].
/// `sh` sets the limit, because a `pre_exec` would need `unsafe`, and `exec`s
/// git; the arguments never go through its parser.
fn memory_limited_git() -> Command {
    let mut cmd = Command::from(gitquarry_config::child_command("sh"));
    cmd.args(["-c", "ulimit -d \"$1\" || exit 125; shift; exec git \"$@\"", "sh"])
        .arg((REFS_MAX_MEMORY / 1024).to_string());
    cmd
}

async fn run_text(git_dir: Option<&Path>, args: &[&OsStr]) -> Result<String> {
    let out = run(git_dir, args).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

fn describe(args: &[&OsStr]) -> String {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Full ref names with their current sha — [`ls_remote_refs`]'s local-side
/// counterpart, needed by the three-way sync comparison against a mirror's
/// `last_synced` and the external side's own current state.
pub async fn list_refs_with_sha(git_dir: &Path) -> Result<std::collections::HashMap<String, String>> {
    let out = run_text(
        Some(git_dir),
        &[
            OsStr::new("for-each-ref"),
            OsStr::new("--format=%(refname)%09%(objectname)"),
            OsStr::new("refs/"),
        ],
    )
    .await?;
    let mut refs = std::collections::HashMap::new();
    for line in out.lines() {
        if let Some((name, sha)) = line.split_once('\t') {
            refs.insert(name.to_string(), sha.to_string());
        }
    }
    Ok(refs)
}

/// Whether `sha` names a commit once every tag object in front of it is
/// peeled off (`<sha>^{}`). A tag can name a tree or a blob, which
/// `merge-base` refuses outright, so a caller must ask this before ordering a
/// tag by ancestry. `sha` must already be in `git_dir`.
pub(crate) async fn peels_to_commit(git_dir: &Path, sha: &str) -> Result<bool> {
    let peeled = format!("{sha}^{{}}");
    let kind = run_text(
        Some(git_dir),
        &[
            OsStr::new("cat-file"),
            OsStr::new("-t"),
            OsStr::new("--end-of-options"),
            OsStr::new(&peeled),
        ],
    )
    .await?;
    Ok(kind == "commit")
}

/// The date an object carries, in seconds since the epoch: the committer
/// date of a commit, the tagger date of a tag object. `None` for a tree, a
/// blob, or a tag object without a tagger line (git before 0.99.1 wrote
/// none, and nothing makes a forge's tag object carry one).
///
/// Read from the object's own header (`cat-file -p`), whose `committer` and
/// `tagger` lines end in `<seconds> <offset>`
/// ([git: signature format](https://git-scm.com/docs/signature-format), which shows
/// both headers).
pub(crate) async fn object_date(git_dir: &Path, sha: &str) -> Result<Option<i64>> {
    let kind = run_text(
        Some(git_dir),
        &[
            OsStr::new("cat-file"),
            OsStr::new("-t"),
            OsStr::new("--end-of-options"),
            OsStr::new(sha),
        ],
    )
    .await?;
    let field = match kind.as_str() {
        "commit" => "committer ",
        "tag" => "tagger ",
        _ => return Ok(None),
    };
    let raw = run(
        Some(git_dir),
        &[
            OsStr::new("cat-file"),
            OsStr::new("-p"),
            OsStr::new("--end-of-options"),
            OsStr::new(sha),
        ],
    )
    .await?;
    let text = String::from_utf8_lossy(&raw);
    Ok(text
        .lines()
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix(field))
        .and_then(|ident| ident.rsplit(' ').nth(1))
        .and_then(|secs| secs.parse().ok()))
}

/// Every ref `url` currently advertises, as a ref-name -> sha map.
///
/// `--refs`, not a plain `ls-remote`: the default output also carries the
/// peeled `refs/tags/<x>^{}` line for every annotated tag (and `HEAD`),
/// and `^{}` is not a ref name a refspec can name at all — a caller that
/// took those for real refs tried to `fetch`/`push` them and got
/// `fatal: invalid refspec 'refs/tags/<x>^{}'` on every tick, for every
/// repo carrying a single annotated tag.
///
/// `token` reaches `git` through [`TOKEN_ENV`], never through `url` or
/// argv. `Err` still goes through [`redact_url`]: a remote can echo a URL
/// of its own choosing back at us in an error line.
pub async fn ls_remote_refs(url: &str, token: &str) -> Result<std::collections::HashMap<String, String>> {
    let raw = run_authed_with(
        memory_limited_git(),
        None,
        token,
        &[
            OsStr::new("ls-remote"),
            OsStr::new("--refs"),
            OsStr::new("--end-of-options"),
            OsStr::new(url),
        ],
        None,
    )
    .await
    .map_err(|e| {
        let message = redact_url(&e.to_string());
        match RemoteFlood::from_failed_run(&message, REFS_MAX_MEMORY) {
            Some(flood) => anyhow::Error::new(flood),
            None => anyhow::anyhow!(message),
        }
    })?;
    let out = String::from_utf8_lossy(&raw).trim().to_string();
    let mut refs = std::collections::HashMap::new();
    for line in out.lines() {
        if let Some((sha, name)) = line.split_once('\t') {
            refs.insert(name.to_string(), sha.to_string());
        }
    }
    Ok(refs)
}

/// The branch `url`'s `HEAD` names, `None` when it names none: a detached or
/// missing `HEAD`, or one on a branch without commits yet.
///
/// A call of its own: [`ls_remote_refs`] can't ask for it and keep `--refs`,
/// which is also what drops the names git itself finds malformed.
///
/// Same out-of-band credential as [`ls_remote_refs`].
///
/// # Errors
///
/// The remote can't be reached or refuses the credential.
pub async fn remote_default_branch(url: &str, token: &str) -> Result<Option<String>> {
    let raw = run_authed_with(
        memory_limited_git(),
        None,
        token,
        &[
            OsStr::new("ls-remote"),
            OsStr::new("--symref"),
            OsStr::new("--end-of-options"),
            OsStr::new(url),
            OsStr::new("HEAD"),
        ],
        None,
    )
    .await
    .map_err(|e| anyhow::anyhow!(redact_url(&e.to_string())))?;
    // The pattern also matches a ref whose last component is `HEAD`.
    Ok(String::from_utf8_lossy(&raw)
        .lines()
        .filter_map(|line| line.strip_prefix("ref: ")?.strip_suffix("\tHEAD"))
        .find(|name| name.starts_with("refs/heads/") && crate::validate::validate_mirror_ref_name(name).is_ok())
        .map(str::to_string))
}

/// `git push` against `url`, which does its own wire negotiation — no pack
/// building here, unlike the pre-receive hook's push-to-S3 path.
///
/// Same out-of-band credential as [`ls_remote_refs`].
pub async fn push_to_remote_url(
    bare_repo: &Path,
    url: &str,
    token: &str,
    refspecs: &[String],
    pack_memory: Option<u64>,
) -> Result<()> {
    push(bare_repo, url, token, &[], refspecs, pack_memory).await
}

/// [`push_to_remote_url`] with `--atomic`: every ref moves or none does. A
/// remote that can't do atomic pushes refuses the whole push rather than
/// applying part of it.
pub async fn push_atomic_to_remote_url(
    bare_repo: &Path,
    url: &str,
    token: &str,
    refspecs: &[String],
    pack_memory: Option<u64>,
) -> Result<()> {
    push(bare_repo, url, token, &[OsStr::new("--atomic")], refspecs, pack_memory).await
}

/// [`push_atomic_to_remote_url`] that may also replace the refs named in
/// `leases`, each `(ref, expected)`: git moves such a ref, fast-forward or
/// not, only if the remote still holds `expected` there when the push
/// lands, and an empty `expected` means "must not exist". Never a bare
/// `--force`: a ref somebody moved since `expected` was read refuses the
/// whole atomic push. See
/// [git-push: --force-with-lease](https://git-scm.com/docs/git-push#Documentation/git-push.txt---force-with-leaseltrefnamegtltexpectgt).
pub async fn push_atomic_with_leases(
    bare_repo: &Path,
    url: &str,
    token: &str,
    leases: &[(String, String)],
    refspecs: &[String],
    pack_memory: Option<u64>,
) -> Result<()> {
    let flags: Vec<String> = leases
        .iter()
        .map(|(name, expected)| format!("--force-with-lease={name}:{expected}"))
        .collect();
    let mut all = vec![OsStr::new("--atomic")];
    all.extend(flags.iter().map(OsStr::new));
    push(bare_repo, url, token, &all, refspecs, pack_memory).await
}

async fn push(
    bare_repo: &Path,
    url: &str,
    token: &str,
    flags: &[&OsStr],
    refspecs: &[String],
    pack_memory: Option<u64>,
) -> Result<()> {
    let mut args: Vec<&OsStr> = vec![OsStr::new("push")];
    args.extend_from_slice(flags);
    args.extend([OsStr::new("--end-of-options"), OsStr::new(url)]);
    args.extend(refspecs.iter().map(OsStr::new));
    run_authed(Some(bare_repo), token, &args, pack_memory)
        .await
        .map_err(|e| anyhow::anyhow!(redact_url(&e.to_string())))?;
    Ok(())
}

/// Whether git would let `ref_name` move to `sha` in `git_dir`, asked with a
/// transaction that is prepared and then aborted, so nothing moves. It takes
/// git's own answer because a name it refuses (its format, a component longer
/// than the filesystem takes, `a` next to `a/b`) would, once in the manifest,
/// fail every later sync of the served mirror.
///
/// git holds the ref's lock file meanwhile, so it isn't killed when the future
/// is dropped: it aborts by itself once its input ends, and removes the lock.
///
/// # Errors
///
/// git refuses the update, or can't be run.
pub(crate) async fn check_ref_update(git_dir: &Path, ref_name: &str, sha: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    // `-z`: the name is the remote's, and in the line format a space in it
    // would shift the fields after it.
    let input = format!("start\0update {ref_name}\0{sha}\0\0prepare\0abort\0");
    let mut cmd = Command::from(gitquarry_config::child_command("git"));
    isolate(cmd.as_std_mut())?;
    let mut child = cmd
        .env("GIT_DIR", git_dir)
        .args(["update-ref", "-z", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("couldn't run git update-ref")?;
    let mut stdin = child.stdin.take().context("git update-ref has no stdin")?;
    // git may refuse and exit before reading it all; its exit says why.
    let written = stdin.write_all(input.as_bytes()).await;
    drop(stdin);
    let out = child.wait_with_output().await.context("git update-ref")?;
    if !out.status.success() {
        bail!(
            "git refuses '{ref_name}': {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    written.context("writing to git update-ref")
}

/// Moves every object `quarantine`'s object store holds into `served`'s, a
/// pack's `.idx` after the rest of it: git finds a pack by its index, so an
/// index must never appear before the pack it describes. An object `served`
/// already has stays as it is. Both must be on one filesystem, which a
/// quarantine made with `gitquarry_core::git::scratch_dir(served)` is.
///
/// # Errors
///
/// A listing or rename failing; whatever was moved before stays moved, which
/// only adds objects `served` may not reference yet.
pub(crate) async fn adopt_objects(quarantine: &Path, served: &Path) -> Result<()> {
    let from = quarantine.join("objects");
    let to = served.join("objects");
    tokio::task::spawn_blocking(move || adopt_objects_blocking(&from, &to))
        .await
        .context("moving the fetched objects panicked")?
}

fn adopt_objects_blocking(from: &Path, to: &Path) -> Result<()> {
    let move_new = |src: &Path, dst: &Path| -> Result<()> {
        if !dst.exists() {
            std::fs::rename(src, dst).with_context(|| format!("moving {} to {}", src.display(), dst.display()))?;
        }
        Ok(())
    };
    for entry in std::fs::read_dir(from).with_context(|| format!("listing {}", from.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "pack" {
            let mut files: Vec<_> = std::fs::read_dir(entry.path())?
                .map(|e| e.map(|e| e.path()))
                .collect::<std::io::Result<_>>()?;
            files.retain(|p| p.file_name().is_some_and(|n| !n.to_string_lossy().starts_with("tmp_")));
            files.sort_by_key(|p| p.extension().is_some_and(|ext| ext == "idx"));
            std::fs::create_dir_all(to.join("pack"))?;
            for file in files {
                let dst = to.join("pack").join(file.file_name().unwrap_or_default());
                move_new(&file, &dst)?;
            }
        } else if name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            let dir = to.join(&*name);
            std::fs::create_dir_all(&dir)?;
            for object in std::fs::read_dir(entry.path())? {
                let object = object?;
                move_new(&object.path(), &dir.join(object.file_name()))?;
            }
        }
    }
    Ok(())
}

/// How often [`fetch_untrusted`] measures the quarantine while git writes
/// into it: what git can write between two looks is all it can overshoot by.
const QUARANTINE_POLL: Duration = Duration::from_millis(50);

/// What [`fetch_untrusted`] did with the size budget it was given.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum Fetched {
    Done,
    /// The quarantine went over the budget, during the fetch or by the end
    /// of it. git was killed, and the refs the refspecs name may be missing
    /// or point at objects that never arrived: the quarantine is only fit
    /// to be thrown away.
    OverBudget,
}

/// Fetches `refspecs` from `url` into `quarantine`, a bare repo of its own,
/// for content nobody has vetted yet (a public pull request,
/// `docs/publish-mirror-inbound-concept.md` §3.1 and §3.12): every object is
/// fsck'd as it arrives, no hook can run, and neither tags nor submodules
/// come along. Bounded in time only by [`GIT_OP_TIMEOUT`]; a caller with a
/// tighter budget wraps the future in its own timeout, and dropping it kills
/// git.
///
/// Bounded in disk by `max_bytes`, everything under `quarantine` counted,
/// watched while git runs: git has no client-side cap on what a fetch takes
/// in (`receive.maxInputSize` binds only the receiving end of a push,
/// [git-config](https://git-scm.com/docs/git-config#Documentation/git-config.txt-receivemaxInputSize)),
/// so a remote could otherwise fill the disk for as long as the timeout
/// lets it.
///
/// git runs with none of this process's environment but `PATH` and the proxy
/// and TLS settings [`isolate`] passes, and with no user or system config: only the flags set here configure it.
///
/// Same out-of-band credential as [`push_to_remote_url`].
pub async fn fetch_untrusted(
    quarantine: &Path,
    url: &str,
    token: &str,
    refspecs: &[String],
    max_bytes: u64,
    pack_memory: Option<u64>,
) -> Result<Fetched> {
    let fetch = fetch_untrusted_unbounded(quarantine, url, token, refspecs, pack_memory);
    let watch = async {
        let mut tick = tokio::time::interval(QUARANTINE_POLL);
        loop {
            tick.tick().await;
            if quarantine_bytes(quarantine).await? > max_bytes {
                return anyhow::Ok(());
            }
        }
    };
    // Losing the race drops the fetch future, which kills git and its helpers.
    tokio::select! {
        fetched = fetch => fetched?,
        over = watch => {
            over?;
            return Ok(Fetched::OverBudget);
        }
    }
    if quarantine_bytes(quarantine).await? > max_bytes {
        return Ok(Fetched::OverBudget);
    }
    Ok(Fetched::Done)
}

async fn quarantine_bytes(quarantine: &Path) -> Result<u64> {
    let dir = quarantine.to_path_buf();
    tokio::task::spawn_blocking(move || bytes_on_disk(&dir))
        .await
        .context("the quarantine size walk panicked")?
}

/// Bytes under `dir`, every file counted by its own size. Symlinks are
/// counted as links and never followed: git writes none in a bare repo,
/// and one would otherwise let the count wander outside it. An entry that
/// vanishes mid-walk is git renaming or dropping a temporary file, not an
/// error.
fn bytes_on_disk(dir: &Path) -> Result<u64> {
    let gone = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    let mut total = 0u64;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if gone(&error) => continue,
            Err(error) => return Err(error).with_context(|| format!("listing {}", dir.display())),
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
            let meta = match std::fs::symlink_metadata(entry.path()) {
                Ok(meta) => meta,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(error).with_context(|| format!("reading {}", entry.path().display())),
            };
            if meta.is_dir() {
                pending.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

/// The `protocol.<name>.allow` setting that lets git use the one transport
/// `url` itself names, and nothing else: with `protocol.allow=never` in front
/// of it, a remote can't steer the fetch onto another transport (`ext::`
/// runs a command, `file` reads this host's disk). A string with no
/// `scheme://` is a local path, which only a test or an operator writing the
/// bucket by hand can store (see `validate::check_host_allowed`). `None` for
/// any other scheme, which then has no transport at all.
/// [git-config: protocol.allow](https://git-scm.com/docs/git-config#Documentation/git-config.txt-protocolallow).
fn allowed_transport(url: &str) -> Option<&'static str> {
    match url.split_once("://") {
        None => Some("protocol.file.allow=always"),
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("https") => Some("protocol.https.allow=always"),
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("http") => Some("protocol.http.allow=always"),
        Some(_) => None,
    }
}

async fn fetch_untrusted_unbounded(
    quarantine: &Path,
    url: &str,
    token: &str,
    refspecs: &[String],
    pack_memory: Option<u64>,
) -> Result<()> {
    let mut args: Vec<&OsStr> = ["-c", "protocol.allow=never"].into_iter().map(OsStr::new).collect();
    if let Some(transport) = allowed_transport(url) {
        args.extend([OsStr::new("-c"), OsStr::new(transport)]);
    }
    args.extend(
        [
            // A fetch into a scratch repo that is thrown away afterwards: an
            // automatic gc there only costs time under the caller's timeout.
            "-c",
            "gc.auto=0",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "fetch.fsckObjects=true",
            "-c",
            "transfer.fsckObjects=true",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--end-of-options",
        ]
        .into_iter()
        .map(OsStr::new),
    );
    args.push(OsStr::new(url));
    args.extend(refspecs.iter().map(OsStr::new));
    run_authed(Some(quarantine), token, &args, pack_memory)
        .await
        .map_err(|e| anyhow::anyhow!(redact_url(&e.to_string())))?;
    Ok(())
}

/// Fetches `ref_name`'s tip commit and its tree from `url` into `bare_repo`
/// without moving any ref (depth 1): enough for a local commit built on top
/// of it to be pushed as a fast-forward without the remote's whole history.
pub async fn fetch_tip_from_remote_url(
    bare_repo: &Path,
    url: &str,
    token: &str,
    ref_name: &str,
    pack_memory: Option<u64>,
) -> Result<()> {
    run_authed(
        Some(bare_repo),
        token,
        &[
            OsStr::new("fetch"),
            OsStr::new("--depth=1"),
            OsStr::new("--end-of-options"),
            OsStr::new(url),
            OsStr::new(ref_name),
        ],
        pack_memory,
    )
    .await
    .map_err(|e| anyhow::anyhow!(redact_url(&e.to_string())))?;
    Ok(())
}

/// Strips the userinfo segment (`://<user>:<token>@` -> `://`) from every
/// URL-shaped substring of `text` — not just the first: a `git` failure
/// message can embed the same credentialed URL twice (once in the argv
/// [`describe`]s, once echoed back in stderr on an auth failure), and both
/// occurrences must go before this ever reaches a log line or the web UI's
/// error text for an `ExternalMirror` sync. Scans for `://` rather than
/// parsing a real URL type: cheap, and every caller here only ever has one
/// scheme (`https://`) to worry about.
pub fn redact_url(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_pos) = rest.find("://") {
        let scheme_end = scheme_pos + 3;
        out.push_str(&rest[..scheme_end]);
        let after_scheme = &rest[scheme_end..];
        let boundary = after_scheme
            .find(|c: char| c.is_whitespace())
            .unwrap_or(after_scheme.len());
        rest = match after_scheme[..boundary].find('@') {
            Some(at_pos) => &after_scheme[at_pos + 1..],
            None => after_scheme,
        };
    }
    out.push_str(rest);
    out
}

/// [`redact_url`], then every literal occurrence of each non-empty secret
/// replaced. The URL pass alone misses a credential echoed in any other
/// shape: a `remote:` line from the forge or a proxy, an API error body
/// quoting the `Authorization` header back. Run it before any cap on the
/// text's length, so a cut can't leave part of a secret behind.
pub(crate) fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    secrets
        .iter()
        .filter(|secret| !secret.is_empty())
        .fold(redact_url(text), |out, secret| out.replace(secret, "<redacted>"))
}
