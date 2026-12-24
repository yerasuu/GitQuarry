//! `gitquarry fsck --unfinished-repos`: the front of
//! [`gitquarry_core::domain::unfinished_creation`], which decides what may be
//! deleted.

use anyhow::{Result, bail};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::domain::unfinished_creation::{self, Action, Leftover, State};
use gitquarry_core::storage::{Backend, REPOS_PREFIX};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

pub(super) async fn run(backend: &Arc<dyn Backend>, cipher: &Cipher, apply: bool) -> Result<()> {
    let action = if apply { Action::Apply } else { Action::Report };
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let leftovers = unfinished_creation::sweep(backend, cipher, action, now).await?;
    if leftovers.is_empty() {
        info!("gitquarry: no objects of unfinished repos.");
        return Ok(());
    }

    for leftover in &leftovers {
        report(leftover);
    }
    let count = |wanted: fn(&State) -> bool| leftovers.iter().filter(|leftover| wanted(&leftover.state)).count();
    let failed = count(|state| matches!(state, State::Failed(_)));
    if failed > 0 {
        bail!("{failed} unfinished repo(s) couldn't be noted or deleted, see above");
    }
    if apply {
        info!(
            "gitquarry: {} unfinished repo(s) deleted.",
            count(|state| *state == State::Removed)
        );
    } else {
        info!(
            "(dry-run -- nothing was noted or deleted; --apply would delete {} of them now)",
            count(|state| *state == State::Removable)
        );
    }
    Ok(())
}

fn report(leftover: &Leftover) {
    let Leftover {
        uid,
        objects,
        bytes,
        state,
    } = leftover;
    let what = format!("{REPOS_PREFIX}/{uid}: {objects} object(s), {bytes} bytes");
    match state {
        State::WasARepo => warn!(
            "  - {what}: a repo that lost its refs.json, never deleted here; 'gitquarry restore --repo {uid}' brings it \
             back from a backup"
        ),
        State::HoldsData => warn!(
            "  - {what}: holds issues, a board, milestones or release trash, never deleted here; look at it before \
             removing it by hand"
        ),
        State::NotNoted => info!("  - {what}: not noted yet, the first --apply starts its 24 hours"),
        State::Waiting { secs } => info!(
            "  - {what}: may still be under way, can be deleted in {} hour(s) if nothing changes",
            secs.div_ceil(3600)
        ),
        State::Removable => info!("  - {what}: unchanged for 24 hours, --apply deletes it"),
        State::Removed => info!("  - {what}: deleted"),
        State::Changed => warn!("  - {what}: changed just now, nothing was deleted"),
        State::Failed(e) => warn!("  - {what}: {e}"),
    }
}
