//! Ending a git run together with the helpers it started.

use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group};

/// Kills a git run's whole process group when dropped, which is what happens
/// to a run past its timeout and to one cut by a drain. Killing git
/// alone is not enough: its `git-remote-http` stays connected to the remote for
/// as long as the remote likes, and holds whatever it is sent meanwhile.
///
/// Declare it after the child it is for, so that it drops first: git is not
/// reaped yet then, and its pid can't have become another process's group.
#[must_use]
pub struct KillGroup(Option<Pid>);

impl KillGroup {
    /// `pid` must have been started as the leader of a group of its own
    /// (`process_group(0)`).
    pub fn led_by(pid: Option<u32>) -> Self {
        Self(pid.and_then(|pid| i32::try_from(pid).ok()).and_then(Pid::from_raw))
    }

    /// Call it once the run ended and its pipes are closed, when no helper is
    /// left and the pid is free to be used again.
    pub fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KillGroup {
    fn drop(&mut self) {
        // `SRCH` is a group that already exited on its own.
        if let Some(pid) = self.0
            && let Err(e) = kill_process_group(pid, Signal::KILL)
            && e != Errno::SRCH
        {
            tracing::warn!(error = %e, "couldn't kill a git run against a remote");
        }
    }
}
