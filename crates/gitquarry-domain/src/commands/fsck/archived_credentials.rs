//! `gitquarry fsck --archived-credentials`: the one-off sweep for sealed
//! copies of deleted credentials that s3db archived under
//! `<prefix>/.history/<name>/` before deletes purged them (#336-#338).
//! Since then each delete sweeps its own collection, so what is left sits in
//! a collection nobody has deleted from again; for the per-user and per-repo
//! ones that may be never.
//!
//! Every collection here is one whose delete path already calls
//! `forget_deleted_history` or its counterpart for tokens, which is what guarantees it is written with
//! plain `put` and holds nothing under `.history/` worth keeping.

use anyhow::{Context, Result, bail};
use gitquarry_core::auth::domain::pat;
use gitquarry_core::auth::entities::{PersonalAccessToken, User};
use gitquarry_core::auth::federation_token::forget_revoked_tokens;
use gitquarry_core::crypto::bootstrap::open_cipher;
use gitquarry_core::storage::history::{deleted_history, forget_deleted_history};
use gitquarry_core::storage::{Backend, REPOS_PREFIX, list_all_keys};
use gitquarry_wire::without_contents;
use s3db::{Collection, Entity};
use std::collections::BTreeSet;
use tracing::{info, warn};

/// `gitquarry_federation::entities::AccessToken`'s collection, written by
/// the federation binary, which this crate can't depend on.
const FEDERATION_TOKENS: &str = ".conf/tokens";
/// `gitquarry_federation::access::peer_tokens`: one collection per user,
/// `.conf/peer-tokens/<user_uid>`.
const PEER_TOKENS_ROOT: &str = ".conf/peer-tokens";
/// `gitquarry_mirror_external::access` and `::publish`: one collection per
/// repo, `repos/<uid>/mirrors` and `repos/<uid>/publish-mirrors`.
const EXTERNAL_MIRRORS: &str = "mirrors";
const PUBLISH_MIRRORS: &str = "publish-mirrors";
/// `gitquarry_core::domain::webhook`: one collection per repo,
/// `repos/<uid>/webhooks`, each entry holding a signing secret.
const WEBHOOKS: &str = "webhooks";

struct Swept {
    label: &'static str,
    collection: Collection,
    copies: usize,
    /// Records of when a copy was archived, left without it.
    lone_times: usize,
}

impl Swept {
    fn is_clean(&self) -> bool {
        self.copies == 0 && self.lone_times == 0
    }
}

pub(super) async fn run(backend: &dyn Backend, passphrase: &str, apply: bool) -> Result<()> {
    let found = scan(backend).await?;
    let total: usize = found.iter().map(|swept| swept.copies).sum();
    let lone_times: usize = found.iter().map(|swept| swept.lone_times).sum();
    info!(
        "total: {total} archived copies of deleted entries{}",
        and_times(lone_times)
    );
    if total == 0 && lone_times == 0 {
        info!("nothing to purge, nothing was changed");
        return Ok(());
    }
    if !apply {
        info!("dry run: nothing was changed; run again with --apply to forget these");
        return Ok(());
    }

    for swept in found.iter().filter(|swept| !swept.is_clean()) {
        // Keep going: the re-count below reports every collection still
        // holding copies, not just the first that failed.
        if let Err(e) = purge(backend, passphrase, &swept.collection).await {
            warn!(collection = %swept.collection.prefix, "purge failed: {}", without_contents(&e));
        }
    }

    info!("re-counting after the purge:");
    let found = scan(backend).await?;
    if !found.iter().all(Swept::is_clean) {
        let copies: usize = found.iter().map(|swept| swept.copies).sum();
        let times = and_times(found.iter().map(|swept| swept.lone_times).sum());
        bail!("{copies} archived copies of deleted entries{times} are still in the bucket after the purge");
    }
    info!(
        "verified: {total} archived copies forgotten{}, none left",
        and_times(lone_times)
    );
    Ok(())
}

/// The copies of tokens go with the index entries only they name.
async fn purge(backend: &dyn Backend, passphrase: &str, collection: &Collection) -> Result<()> {
    let is_pat = collection.prefix == PersonalAccessToken::COLLECTION.prefix;
    if !is_pat && collection.prefix != FEDERATION_TOKENS {
        return forget_deleted_history(backend, collection).await;
    }
    let cipher = open_cipher(backend, passphrase).await?;
    if is_pat {
        pat::forget_revoked(backend, &cipher).await
    } else {
        forget_revoked_tokens(backend, &cipher).await
    }
}

/// Counts every credential collection and logs one line per collection, or
/// per scope for the per-user and per-repo ones (a single `*` line when no
/// scope has copies).
async fn scan(backend: &dyn Backend) -> Result<Vec<Swept>> {
    let mut found = Vec::new();
    for (label, collection) in [
        ("users", User::COLLECTION),
        ("personal access tokens", PersonalAccessToken::COLLECTION),
        (
            "federation access tokens",
            Collection::new(FEDERATION_TOKENS).without_history(),
        ),
    ] {
        let swept = count(backend, label, collection).await?;
        report(&swept);
        found.push(swept);
    }

    let peer_keys = list_all_keys(backend, &format!("{PEER_TOKENS_ROOT}/"))
        .await
        .context("listing peer credentials")?;
    let repo_keys = list_all_keys(backend, &format!("{REPOS_PREFIX}/"))
        .await
        .context("listing repos")?;
    for (label, keys, root, sub) in [
        ("peer credentials", &peer_keys, PEER_TOKENS_ROOT, None),
        ("external mirrors", &repo_keys, REPOS_PREFIX, Some(EXTERNAL_MIRRORS)),
        ("publish mirrors", &repo_keys, REPOS_PREFIX, Some(PUBLISH_MIRRORS)),
        ("webhooks", &repo_keys, REPOS_PREFIX, Some(WEBHOOKS)),
    ] {
        let mut any = false;
        for prefix in scopes_with_history(keys, root, sub) {
            let swept = count(backend, label, Collection::new_owned(prefix).without_history()).await?;
            if !swept.is_clean() {
                report(&swept);
                any = true;
            }
            found.push(swept);
        }
        if !any {
            let scope = sub.map_or_else(|| format!("{root}/*"), |sub| format!("{root}/*/{sub}"));
            info!("{label} {scope}: 0 archived copies of deleted entries");
        }
    }
    Ok(found)
}

async fn count(backend: &dyn Backend, label: &'static str, collection: Collection) -> Result<Swept> {
    let history = deleted_history(backend, &collection)
        .await
        .with_context(|| format!("counting archived copies under {}/.history/", collection.prefix))?;
    Ok(Swept {
        label,
        collection,
        copies: history.copies.len(),
        lone_times: history.lone_times.len(),
    })
}

fn report(swept: &Swept) {
    info!(
        "{} {}: {} archived copies of deleted entries{}",
        swept.label,
        swept.collection.prefix,
        swept.copies,
        and_times(swept.lone_times)
    );
}

/// They hold no secret, so they are told apart from the copies, which do.
fn and_times(lone_times: usize) -> String {
    match lone_times {
        0 => String::new(),
        n => format!(" and {n} records of when a copy already gone was archived"),
    }
}

/// The `<root>/<id>[/<sub>]` collection prefixes that have anything under
/// their `.history/`, read from `keys` (a listing of `<root>/`). Found from
/// the keys rather than from the live users or repos, so copies left in the
/// scope of a user or repo that is itself gone are swept too.
///
/// `root` itself is one of them where a sister's secret was deleted on the
/// `files` engine: it is under an empty uid, and a listing drops that segment.
fn scopes_with_history(keys: &[String], root: &str, sub: Option<&str>) -> BTreeSet<String> {
    keys.iter()
        .filter_map(|key| {
            let under_root = key.strip_prefix(root)?.strip_prefix('/')?;
            if sub.is_none() && under_root.starts_with(".history/") {
                return Some(root.to_string());
            }
            let (id, rest) = under_root.split_once('/')?;
            let rest = match sub {
                Some(sub) => rest.strip_prefix(sub)?.strip_prefix('/')?,
                None => rest,
            };
            rest.starts_with(".history/").then(|| match sub {
                Some(sub) => format!("{root}/{id}/{sub}"),
                None => format!("{root}/{id}"),
            })
        })
        .collect()
}
