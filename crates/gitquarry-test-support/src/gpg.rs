//! A throwaway GnuPG home that takes its daemons with it.

use std::path::Path;
use std::process::Command;

/// A private `GNUPGHOME` in a temporary directory. Generating or using a secret
/// key starts `gpg-agent` and `scdaemon` for it; dropping this stops those, and
/// no other home's, before the directory is removed.
pub struct GpgHome(tempfile::TempDir);

impl GpgHome {
    /// # Panics
    ///
    /// If the directory can't be created.
    #[expect(
        clippy::new_without_default,
        reason = "creating it touches the filesystem and can panic"
    )]
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("creating a gpg home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("restricting the gpg home");
        }
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for GpgHome {
    fn drop(&mut self) {
        // Always with `--homedir`: without it `gpgconf` stops the developer's
        // own agents. A missing `gpgconf` means no `gpg` started any.
        let _ = Command::new("gpgconf")
            .arg("--homedir")
            .arg(self.path())
            .args(["--kill", "all"])
            .output();
    }
}
