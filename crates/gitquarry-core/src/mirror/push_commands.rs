//! The commands at the start of a push, read as they go by on their way to
//! `git receive-pack`: what the `pre-receive` hook can't learn from git.

use super::git_refusal::Landing;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Left in the mirror while an atomic push runs. A file, because the
/// capabilities arrive after the process that will run the hook has started,
/// when its environment is already fixed.
const ATOMIC_PUSH: &str = ".gitquarry-atomic-push";

/// Forgets the last push. Every `receive-pack` starts with it, under the
/// mirror's exclusive lock.
pub(super) fn forget(mirror: &Path) -> Result<()> {
    let path = mirror.join(ATOMIC_PUSH);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// How git will land the push whose hook is running in `mirror`.
pub(super) async fn landing(mirror: &Path) -> Result<Landing> {
    let path = mirror.join(ATOMIC_PUSH);
    let atomic = tokio::fs::try_exists(&path)
        .await
        .with_context(|| format!("looking for {}", path.display()))?;
    Ok(if atomic { Landing::Atomic } else { Landing::DeletesFirst })
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Commands {
    /// More of them to come: keep calling [`PushCommands::observe`].
    Reading,
    /// All seen, the pack comes next.
    Seen,
    /// One has a line break inside. git gives the hook a command per line, so
    /// the hook would take it for two refs while git refuses it as one.
    Malformed,
}

/// Reads the pkt-lines of
/// [git's push request](https://git-scm.com/docs/gitprotocol-pack#_reference_update_request_and_packfile_transfer)
/// up to the flush that ends the commands.
pub(crate) struct PushCommands {
    mirror: PathBuf,
    pending: Vec<u8>,
    state: Commands,
}

impl PushCommands {
    pub(crate) fn new(mirror: &Path) -> Self {
        PushCommands {
            mirror: mirror.to_path_buf(),
            pending: Vec::new(),
            state: Commands::Reading,
        }
    }

    /// Takes the next bytes the client sent. git must get them only after
    /// this returns, and not at all when it fails or answers
    /// [`Commands::Malformed`].
    ///
    /// # Errors
    ///
    /// The mirror can't be written to.
    pub(crate) async fn observe(&mut self, bytes: &[u8]) -> Result<Commands> {
        if self.state != Commands::Reading {
            return Ok(self.state);
        }
        self.pending.extend_from_slice(bytes);
        let mut rest = self.pending.as_slice();
        while let Some((header, body)) = rest.split_at_checked(4) {
            let len = std::str::from_utf8(header)
                .ok()
                .and_then(|hex| usize::from_str_radix(hex, 16).ok());
            // A flush, or something git won't read as a command either.
            let Some(len) = len.and_then(|len| len.checked_sub(4)) else {
                self.state = Commands::Seen;
                break;
            };
            let Some((line, after)) = body.split_at_checked(len) else {
                break;
            };
            rest = after;
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            let command_len = line.iter().position(|b| *b == 0).unwrap_or(line.len());
            let (command, capabilities) = line.split_at(command_len);
            if command.contains(&b'\n') {
                self.state = Commands::Malformed;
                break;
            }
            let atomic = capabilities
                .split(|b| b.is_ascii_whitespace() || matches!(b, 0 | 0x0b))
                .any(|word| word == b"atomic" || word.starts_with(b"atomic="));
            if atomic {
                let path = self.mirror.join(ATOMIC_PUSH);
                tokio::fs::write(&path, "")
                    .await
                    .with_context(|| format!("writing {}", path.display()))?;
            }
        }
        self.pending = match self.state {
            Commands::Reading => rest.to_vec(),
            Commands::Seen | Commands::Malformed => Vec::new(),
        };
        Ok(self.state)
    }
}
