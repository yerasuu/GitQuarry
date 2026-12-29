//! Where a command puts a secret it makes: a new file, the clipboard or the
//! terminal, always chosen by the caller. A command picks and opens the place
//! before it makes anything, so that a place that can't be used leaves nothing
//! behind, and a secret is never only on a stream nobody asked for.

use super::args::Args;
use anyhow::{Context, Result, bail, ensure};
use std::fs::{File, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// What the usage text of every such command says about the three flags.
pub const USAGE: &str = "\
A command that makes a secret needs one of these, or it does nothing:
  --out FILE  write it to a new file only you can read (mode 0600) and print
              the path; an existing file or a symlink is refused
  --copy      put it on the clipboard (wl-copy, xclip, xsel or pbcopy)
  --show      print it on stdout, also when stdout is redirected";

/// A clipboard tool that hangs on a display that isn't answering.
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(10);

/// The destination flags as typed.
#[derive(Default)]
pub struct Choice {
    pub out: Option<PathBuf>,
    pub copy: bool,
    pub show: bool,
}

impl Choice {
    /// Takes `--out`, `--copy` and `--show` from a command whose shape has them.
    pub fn from_args(args: &mut Args) -> Self {
        Self {
            out: args.path("--out"),
            copy: args.switch("--copy"),
            show: args.switch("--show"),
        }
    }

    #[must_use]
    pub fn any(&self) -> bool {
        self.out.is_some() || self.copy || self.show
    }

    /// Opens the destination: `--out` creates its file, empty, and `--copy`
    /// overwrites the clipboard with nothing to find out that it can be
    /// written. Call it before making the secret.
    ///
    /// # Errors
    ///
    /// Not exactly one flag, a file that exists or can't be made, or no
    /// clipboard that works.
    pub async fn prepare(self) -> Result<Destination> {
        let sink = match (self.out, self.copy, self.show) {
            (Some(path), false, false) => Sink::File(NewFile::create(path)?),
            (None, true, false) => Sink::Clipboard(Clipboard::find().await?),
            (None, false, true) => Sink::Terminal,
            (None, false, false) => bail!(
                "say where the secret goes, with one of --out FILE (a new file only you can read), \
                 --copy (the clipboard) or --show (print it on stdout): nothing was done"
            ),
            _ => bail!("--out, --copy and --show: give one"),
        };
        Ok(Destination(sink))
    }
}

/// A place that has been opened and holds no secret yet.
pub struct Destination(Sink);

enum Sink {
    File(NewFile),
    Clipboard(Clipboard),
    Terminal,
}

impl Destination {
    /// Writes the secrets, one per line. The file of `--out` is removed again
    /// unless [`Written::commit`] is called, so that a change that then fails
    /// leaves no file with a secret that opens nothing.
    ///
    /// # Errors
    ///
    /// The file, the clipboard or stdout didn't take all of it.
    pub async fn write(self, secrets: &[&str]) -> Result<Written> {
        let text = secrets.join("\n");
        let written = match self.0 {
            Sink::File(mut new) => {
                new.fill(&text)
                    .with_context(|| format!("couldn't write {}", new.path.display()))?;
                Written::File(new)
            }
            Sink::Clipboard(clipboard) => {
                clipboard.copy(&text).await?;
                Written::Clipboard
            }
            Sink::Terminal => {
                let mut stdout = std::io::stdout().lock();
                writeln!(stdout, "{text}")
                    .and_then(|()| stdout.flush())
                    .context("couldn't write to stdout")?;
                Written::Terminal
            }
        };
        Ok(written)
    }
}

/// A secret that reached its destination.
#[must_use = "the file of --out is removed unless committed"]
pub enum Written {
    File(NewFile),
    Clipboard,
    Terminal,
}

impl Written {
    /// Keeps the file and says on stdout where the secret went. Nothing fails
    /// here: the secret is already delivered, whether or not that can be said.
    pub fn commit(self) {
        let mut stdout = std::io::stdout().lock();
        let _ = match self {
            Written::File(mut new) => {
                new.keep = true;
                writeln!(stdout, "{}", new.path.display())
            }
            Written::Clipboard => writeln!(stdout, "copied"),
            Written::Terminal => Ok(()),
        };
    }
}

/// The file of `--out`, removed on drop unless kept.
pub struct NewFile {
    path: PathBuf,
    file: File,
    keep: bool,
}

impl NewFile {
    fn create(path: PathBuf) -> Result<Self> {
        // `create_new` is O_CREAT|O_EXCL, which refuses whatever is at the
        // path, a symlink to nowhere included.
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("couldn't create {}: nothing was done", path.display()))?;
        let new = Self {
            path,
            file,
            keep: false,
        };
        // The umask may have taken the owner's own bits away.
        new.file
            .set_permissions(Permissions::from_mode(0o600))
            .with_context(|| format!("couldn't set the mode of {}", new.path.display()))?;
        Ok(new)
    }

    fn fill(&mut self, text: &str) -> std::io::Result<()> {
        writeln!(self.file, "{text}")?;
        self.file.sync_all()
    }
}

impl Drop for NewFile {
    fn drop(&mut self) {
        if !self.keep
            && let Err(error) = std::fs::remove_file(&self.path)
        {
            tracing::warn!(path = %self.path.display(), %error, "couldn't remove the unused --out file");
        }
    }
}

/// A program that takes the clipboard's new content on stdin, never as an
/// argument, which every user of the machine can read in the process list.
pub struct Clipboard {
    program: PathBuf,
    args: &'static [&'static str],
}

impl Clipboard {
    async fn find() -> Result<Self> {
        let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let mut candidates: Vec<(&str, &'static [&'static str])> = Vec::with_capacity(4);
        if cfg!(target_os = "macos") {
            candidates.push(("pbcopy", &[]));
        }
        if set("WAYLAND_DISPLAY") {
            candidates.push(("wl-copy", &[]));
        }
        if set("DISPLAY") {
            candidates.push(("xclip", &["-selection", "clipboard"]));
            candidates.push(("xsel", &["--clipboard", "--input"]));
        }
        for (name, args) in candidates {
            if let Some(program) = on_path(name) {
                let clipboard = Self { program, args };
                if clipboard.copy("").await.is_ok() {
                    return Ok(clipboard);
                }
            }
        }
        bail!(
            "--copy found no clipboard it can write: it needs wl-copy under Wayland, xclip or xsel under X11, \
             or pbcopy on macOS, and a session to talk to. Use --out FILE or --show; nothing was done"
        )
    }

    async fn copy(&self, text: &str) -> Result<()> {
        let name = self.program.display();
        // Both outputs go nowhere: xclip and wl-copy leave a process behind
        // that would hold a pipe open for as long as it serves the clipboard.
        let mut child = Command::new(&self.program)
            .args(self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("couldn't run {name}"))?;
        let mut stdin = child.stdin.take().context("the clipboard tool has no stdin")?;
        let status = tokio::time::timeout(CLIPBOARD_TIMEOUT, async {
            stdin.write_all(text.as_bytes()).await?;
            drop(stdin);
            child.wait().await
        })
        .await
        .with_context(|| format!("{name} didn't answer"))?
        .with_context(|| format!("couldn't give {name} the text"))?;
        ensure!(status.success(), "{name} failed ({status})");
        Ok(())
    }
}

/// The first executable called `name` in an absolute directory of `PATH`. A
/// relative one would run whatever the current directory holds, and hand it
/// the secret.
fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| executable(file))
}

fn executable(file: &Path) -> bool {
    std::fs::metadata(file).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}
