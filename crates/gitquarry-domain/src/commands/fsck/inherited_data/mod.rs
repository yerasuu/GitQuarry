//! `gitquarry fsck --inherited-data`: which forks and template copies still
//! hold what a copy used to take from its source and no longer does (#868):
//! draft releases, the release trash and the tracker's data. Read access was
//! enough to fork, so a copy may show its owner what the source never did.
//!
//! Report only, and with no `--apply`: a copy's owner may have worked on what
//! they got since, so what to delete is a person's call.
//!
//! Nothing in the bucket marks an entry as copied. It is worked out from what
//! a copy keeps unchanged, the entry's key and creation date: an entry older
//! than its repo, or one that another repo holds too, can't have been made
//! there ([`verdict`]).

mod origin;
mod scan;
mod verdict;

use anyhow::{Result, bail};
use futures::stream::{self, StreamExt, TryStreamExt};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, remote};
use scan::Repo;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tracing::{info, warn};
use verdict::Finding;

const REPOS_AT_ONCE: usize = 4;

/// Per finding. The rest is only counted: a source with thousands of issues
/// would bury every other finding.
const KEYS_SHOWN: usize = 10;

pub(super) async fn run(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>) -> Result<()> {
    let uids = remote::list_repo_paths(backend.as_ref()).await?;
    let scanned: Vec<(Repo, Vec<String>)> = stream::iter(uids)
        .map(|uid| scan::repo(backend, cipher, uid))
        .buffered(REPOS_AT_ONCE)
        .try_collect()
        .await?;
    let mut unreadable = Vec::new();
    let mut repos = Vec::with_capacity(scanned.len());
    for (repo, failed) in scanned {
        repos.push(repo);
        unreadable.extend(failed);
    }
    date_from_audit(backend, cipher, &mut repos, &mut unreadable).await?;

    let names: HashMap<&Uid, &str> = repos.iter().map(|repo| (&repo.uid, repo.name.as_str())).collect();
    let mut affected = 0usize;
    let mut totals: BTreeMap<&str, usize> = BTreeMap::new();
    for (repo, findings) in repos.iter().zip(verdict::judge(&repos)) {
        if findings.is_empty() {
            continue;
        }
        affected += 1;
        report(repo, &findings, &names);
        for finding in &findings {
            *totals.entry(finding.certainty.label()).or_default() += finding.keys.len();
        }
    }

    let undated = repos.iter().filter(|repo| repo.made_at.is_none()).count();
    if undated > 0 {
        info!(
            "{undated} repo(s) have no creation date, neither in their config nor in the audit trail: what they \
             inherited shows only if another repo still holds it"
        );
    }
    if !unreadable.is_empty() {
        warn!("objects that couldn't be read, so left out of the check:");
        for failed in &unreadable {
            warn!("  - {failed}");
        }
    }
    if affected == 0 {
        info!("no inherited data found -- {} repo(s) checked", repos.len());
    } else {
        let totals: Vec<String> = totals.iter().map(|(label, count)| format!("{count} {label}")).collect();
        info!(
            "{affected} of {} repo(s) hold data that looks inherited, in entries: {}. Nothing was changed",
            repos.len(),
            totals.join(", ")
        );
    }
    if !unreadable.is_empty() {
        bail!(
            "the check is incomplete: {} object(s) couldn't be read",
            unreadable.len()
        );
    }
    Ok(())
}

/// Dates the repos whose config doesn't say when they were made (it does since
/// 0.7.0) from the audit trail, which also names a fork's source.
async fn date_from_audit(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    repos: &mut [Repo],
    unreadable: &mut Vec<String>,
) -> Result<()> {
    if !repos.iter().any(|repo| repo.made_at.is_none() && repo.holds_data()) {
        return Ok(());
    }
    let trail = origin::Trail::read(backend, cipher, unreadable).await?;
    let uids: HashMap<String, Uid> = repos.iter().map(|repo| (repo.name.clone(), repo.uid.clone())).collect();
    for repo in repos.iter_mut().filter(|repo| repo.made_at.is_none()) {
        let Some(creation) = trail.creation_of(&repo.name) else {
            continue;
        };
        repo.made_at = Some(creation.at.clone());
        if repo.source.is_none() {
            repo.source = creation.source.as_ref().and_then(|name| uids.get(name)).cloned();
        }
    }
    Ok(())
}

fn report(repo: &Repo, findings: &[Finding<'_>], names: &HashMap<&Uid, &str>) {
    let label = |uid: &Uid| match names.get(uid) {
        Some(name) => format!("{name} ({uid})"),
        None => format!("a repo that is gone ({uid})"),
    };
    let made = repo.made_at.as_deref().unwrap_or("on an unknown date");
    let source = repo
        .source
        .as_ref()
        .map(|uid| format!(", forked from {}", label(uid)))
        .unwrap_or_default();
    warn!("{}, made {made}{source}:", label(&repo.uid));
    for finding in findings {
        let other = finding.other.map(|uid| format!(": {}", label(uid))).unwrap_or_default();
        warn!(
            "  [{}] {} {}, {}{other}",
            finding.certainty.label(),
            finding.keys.len(),
            finding.kind.label(),
            finding.reason
        );
        for key in finding.keys.iter().take(KEYS_SHOWN) {
            warn!("    - {key}");
        }
        if let Some(more) = finding.keys.len().checked_sub(KEYS_SHOWN).filter(|more| *more > 0) {
            warn!("    ... and {more} more");
        }
    }
}
