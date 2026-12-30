//! Publish mirrors: a private repo published, filtered, to a public remote —
//! `docs/publish-mirror-concept.md`. The entity, the filter, the gates, the
//! dry-run preview (phase 0), the snapshot publish run (phase 1) and the
//! history publish run (phase 2, [`history`]), both behind [`run`]. The
//! rewrite and the preview compute object ids in memory and write nothing;
//! only [`run`] writes objects, into a repository of its own, and pushes
//! from there.
//!
//! Hand-built collection rather than `#[derive(Entity)]`, for the same
//! reason as [`crate::access`]: the collection lives under the repo's own
//! `Uid`, known only at runtime.

pub mod audit;
pub mod epoch;
pub mod filter;
pub mod gc;
mod history;
pub mod inbound;
pub mod inverse;
pub mod log;
mod mapping;
mod objects;
pub mod preview;
pub mod report;
pub mod rewrite;
pub mod run;
mod scratch;
mod secrets;
mod snapshot;

use crate::access::gitquarry_names;
use crate::validate::{
    validate_identity_email, validate_identity_name, validate_mirror_label, validate_mirror_token, validate_mirror_url,
    validate_publish_patterns, validate_publish_ref_pattern, validate_sha, validate_spdx_id, validate_tree_path,
};
use anyhow::{Context, Result, bail};
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::history::forget_deleted_history;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Cas, REPOS_PREFIX};
use gitquarry_core::unwritten::Unwritten;
use s3db::Collection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub use filter::{FilterConfig, FilterMode};

/// Ref namespaces that are never published, whatever a mirror declares.
/// [`PublishMirror::publish_branches`]/[`PublishMirror::publish_tags`] only
/// ever match under `refs/heads/` and `refs/tags/`, so none of these is
/// reachable through them; the list is checked again on every selected ref
/// so that a future change to that matching can't open one by accident.
pub const NEVER_PUBLISHED_REF_PREFIXES: [&str; 3] = ["refs/merge-requests/", "refs/notes/", "refs/gitquarry/"];

/// What an author or committer whose email isn't in the identity map gets.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnmappedPolicy {
    Passthrough,
    /// The default: the module exists for "public licence, private company",
    /// where an internal address on a public commit is itself a leak.
    #[default]
    Block,
}

gitquarry_names!(UnmappedPolicy {
    Passthrough = "passthrough",
    Block = "block",
});

/// One private identity and what it becomes on the public side. Matched on
/// `private`, case-insensitively; `name`, when set, replaces the name too.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentityMapping {
    pub private: String,
    pub public: String,
    #[serde(default)]
    pub name: Option<String>,
}

impl IdentityMapping {
    /// `private public [name]`, the name in as many words as it takes. `None`
    /// for a line without both addresses.
    pub fn from_line(line: &str) -> Option<Self> {
        let mut parts = line.split_whitespace();
        let (private, public) = (parts.next()?, parts.next()?);
        let name = parts.collect::<Vec<_>>().join(" ");
        Some(Self {
            private: private.to_string(),
            public: public.to_string(),
            name: (!name.is_empty()).then_some(name),
        })
    }

    /// The line [`Self::from_line`] reads back.
    pub fn to_line(&self) -> String {
        match &self.name {
            Some(name) => format!("{} {} {name}", self.private, self.public),
            None => format!("{} {}", self.private, self.public),
        }
    }
}

/// A secret-scan finding dismissed once as a false positive, keyed by the
/// exact content it was raised on: a later change to the same path is a new
/// blob and is scanned again. `path` is empty for a commit message, whose
/// `sha` is then the private commit's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecretAllow {
    pub path: String,
    pub sha: String,
}

impl SecretAllow {
    /// `sha [path]`; what it holds is checked by [`validate_publish_mirror`].
    pub fn from_line(line: &str) -> Self {
        let (sha, path) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        Self {
            path: path.trim().to_string(),
            sha: sha.to_string(),
        }
    }

    /// The line [`Self::from_line`] reads back.
    pub fn to_line(&self) -> String {
        format!("{} {}", self.sha, self.path).trim_end().to_string()
    }
}

/// What a publish run puts on the public side.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PublishMode {
    /// One commit per publish holding the filtered tree of each published
    /// branch's head, on top of the previous snapshot: no private history,
    /// no mapping. The right mode for a repo whose history is itself the
    /// sensitive part. Branches only: `publish_tags` is not read.
    #[default]
    Snapshot,
    /// The whole history reachable from the published refs, rewritten
    /// commit by commit, deterministically: the same private history under
    /// the same filter always gives the same public ids, so every publish
    /// within one [`PublishMirror::filter_epoch`] is a fast-forward of the
    /// last. Tags matching `publish_tags` are published too.
    History,
}

gitquarry_names!(PublishMode {
    Snapshot = "snapshot",
    History = "history",
});

/// The forge credential of a publish mirror. Its own type so that `Debug`
/// (a test failure, a `tracing` field) can never print it; s3db seals it at
/// rest like every other field, as [`crate::access::ExternalMirror::token`].
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MirrorToken(String);

impl MirrorToken {
    pub fn new(token: String) -> Self {
        Self(token)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for MirrorToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() {
            "MirrorToken(none)"
        } else {
            "MirrorToken(<redacted>)"
        })
    }
}

/// Author and committer of every snapshot commit. A snapshot squashes many
/// private commits into one, so no private author is the right one to name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Publisher {
    pub name: String,
    pub email: String,
}

/// One publish mirror of a repo.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PublishMirror {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    /// The public remote, checked against the instance's host allowlist at
    /// save time and again at every preview and every publish run.
    #[serde(default)]
    pub remote_url: String,
    #[serde(default)]
    pub token: MirrorToken,
    /// What reads pull requests from the public remote (inbound,
    /// `docs/publish-mirror-inbound-concept.md` §4): meant to be a read-only
    /// token, apart from [`Self::token`], which can push. Empty means none;
    /// the push token stands in for it only when the operator says so.
    #[serde(default)]
    pub inbound_token: MirrorToken,
    /// Whether the periodic sweep publishes this mirror. "Publish now"
    /// works either way.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub mode: PublishMode,
    /// Bumped, by one and only through a confirmed edit, whenever what a
    /// history publish outputs changes (see [`epoch`]). A new epoch
    /// rewrites the whole history and is the only way a publish forces.
    #[serde(default)]
    pub filter_epoch: u32,
    /// `None` blocks every snapshot run at the identity gate.
    #[serde(default)]
    pub publisher: Option<Publisher>,
    /// The authoritative half of the filter; `.gitquarry/publish.toml` in the
    /// source ref can only add to it (see [`filter::RepoFilterFile`]).
    #[serde(default)]
    pub filter: FilterConfig,
    /// Short branch names or `*`/`**` globs, matched under `refs/heads/`.
    #[serde(default)]
    pub publish_branches: BTreeSet<String>,
    /// Short tag names or globs, matched under `refs/tags/`.
    #[serde(default)]
    pub publish_tags: BTreeSet<String>,
    #[serde(default)]
    pub identities: Vec<IdentityMapping>,
    #[serde(default)]
    pub unmapped: UnmappedPolicy,
    /// The SPDX expression the published tree must declare, if any.
    #[serde(default)]
    pub spdx: Option<String>,
    #[serde(default)]
    pub secret_allowlist: Vec<SecretAllow>,
}

impl PublishMirror {
    /// The name to show a person; see `validate::display_name`. Never
    /// stored: an edit form shows [`Self::label`] as it is.
    pub fn display_name(&self) -> String {
        crate::validate::display_name(&self.label, &self.remote_url, &self.id)
    }
}

/// Every field of `mirror` that came from a form, checked before it is stored.
pub fn validate_publish_mirror(mirror: &PublishMirror) -> Result<()> {
    validate_mirror_url(&mirror.remote_url)?;
    validate_mirror_label(&mirror.label)?;
    if !mirror.token.is_empty() {
        validate_mirror_token(mirror.token.expose())?;
    } else if mirror.enabled {
        bail!("an enabled publish mirror needs a token for its public remote");
    }
    if !mirror.inbound_token.is_empty() {
        validate_mirror_token(mirror.inbound_token.expose())?;
    }
    if let Some(publisher) = &mirror.publisher {
        validate_identity_name(&publisher.name)?;
        validate_identity_email(&publisher.email)?;
    }
    validate_publish_patterns(&mirror.filter.include)?;
    validate_publish_patterns(&mirror.filter.exclude)?;
    for pattern in mirror.publish_branches.iter().chain(&mirror.publish_tags) {
        validate_publish_ref_pattern(pattern)?;
    }
    let mut seen = BTreeSet::new();
    for identity in &mirror.identities {
        validate_identity_email(&identity.private)?;
        validate_identity_email(&identity.public)?;
        if let Some(name) = &identity.name {
            validate_identity_name(name)?;
        }
        if !seen.insert(identity.private.to_ascii_lowercase()) {
            bail!("identity {} is mapped twice", identity.private);
        }
    }
    if let Some(spdx) = &mirror.spdx {
        validate_spdx_id(spdx)?;
    }
    for allow in &mirror.secret_allowlist {
        validate_tree_path(&allow.path)?;
        validate_sha(&allow.sha)?;
    }
    Ok(())
}

fn publish_mirrors_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/publish-mirrors")).without_history()
}

/// Whether [`delete`] on `mirror_id` has anything to do: the mirror, or what
/// an earlier deletion of it left behind.
///
/// # Errors
///
/// A bucket error.
pub async fn can_delete(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<bool> {
    Ok(get(ctx, uid, mirror_id).await?.is_some()
        || orphaned_logs(ctx, uid).await?.iter().any(|id| id == mirror_id)
        || unforgotten_copies(ctx, uid).await?.contains(mirror_id))
}

/// Creates a new publish mirror, minting its id: whatever `mirror.id` held
/// is overwritten, so this can never overwrite an existing one.
pub async fn create(ctx: &AppContext, uid: &Uid, mut mirror: PublishMirror) -> Result<PublishMirror> {
    validate_publish_mirror(&mirror).map_err(Unwritten::from_check)?;
    check_host_allowed(ctx, &mirror.remote_url).await?;
    mirror.id = crate::access::generate_mirror_id();
    mirror.filter_epoch = 0;
    match publish_mirrors_collection(uid)
        .put(ctx.backend().as_ref(), &ctx.cipher, &mirror.id, &mirror, None)
        .await?
    {
        Cas::Ok => {
            crate::domain::refresh_mirrors_enabled_index(ctx, uid).await?;
            Ok(mirror)
        }
        Cas::Conflict => bail!("publish mirror id collision, try again"),
    }
}

/// `Ok(Cas::Conflict)` on a lost CAS race, like every other settings-tab
/// save, so the web layer can show its "edited concurrently" flash.
///
/// # Errors
///
/// [`epoch::EpochBumpRequired`] for an edit that changes what a history
/// publish outputs without bumping [`PublishMirror::filter_epoch`];
/// [`crate::domain::HostChangedTokenRequired`] for a move to another scheme,
/// host or port that keeps either stored token; any validation or host-gate
/// refusal; a bucket error.
pub async fn update(ctx: &AppContext, uid: &Uid, mirror: &PublishMirror, expected_etag: &str) -> Result<Cas> {
    validate_publish_mirror(mirror).map_err(Unwritten::from_check)?;
    check_host_allowed(ctx, &mirror.remote_url).await?;
    let Some((stored, _etag)) = get(ctx, uid, &mirror.id).await? else {
        bail!("no such publish mirror");
    };
    // Both tokens go to the remote's host: the push one through git, the
    // inbound one to its forge API.
    for (old, new) in [
        (&stored.token, &mirror.token),
        (&stored.inbound_token, &mirror.inbound_token),
    ] {
        crate::domain::refuse_stored_token_on_new_host(
            &stored.remote_url,
            old.expose(),
            &mirror.remote_url,
            new.expose(),
        )?;
    }
    let log = log::get(ctx, uid, &mirror.id).await?;
    epoch::check_update(&stored, mirror, &log)?;
    let cas = publish_mirrors_collection(uid)
        .put(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &mirror.id,
            mirror,
            Some(expected_etag),
        )
        .await?;
    if cas == Cas::Ok {
        if mirror.filter_epoch != stored.filter_epoch {
            epoch::record_bump(ctx, uid, &mirror.id, stored.filter_epoch).await;
        }
        if mirror.remote_url != stored.remote_url && (log.last_error.is_some() || !log.ref_status.is_empty()) {
            log::forget_status(ctx, uid, &mirror.id).await;
        }
        crate::domain::refresh_mirrors_enabled_index(ctx, uid).await?;
    }
    Ok(cas)
}

pub async fn get(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<Option<(PublishMirror, String)>> {
    get_from(ctx.backend().as_ref(), ctx, uid, mirror_id).await
}

/// [`get`] past the read cache, for a run: what it publishes can't be taken back.
async fn get_latest(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<Option<(PublishMirror, String)>> {
    get_from(ctx.latest_backend().as_ref(), ctx, uid, mirror_id).await
}

async fn get_from(
    backend: &dyn Backend,
    ctx: &AppContext,
    uid: &Uid,
    mirror_id: &str,
) -> Result<Option<(PublishMirror, String)>> {
    let (mirror, etag) = publish_mirrors_collection(uid)
        .get(backend, &ctx.cipher, mirror_id)
        .await?;
    Ok(mirror.zip(etag))
}

/// Every publish mirror of the repo with its etag, sorted by label. A repo
/// has a handful at most, so this is one small GET per mirror.
pub async fn list_with_etags(ctx: &AppContext, uid: &Uid) -> Result<Vec<(PublishMirror, String)>> {
    let collection = publish_mirrors_collection(uid);
    let backend = ctx.backend();
    let ids = collection.list_names(backend.as_ref()).await?;
    let mut mirrors = Vec::with_capacity(ids.len());
    for id in ids {
        if let (Some(mirror), Some(etag)) = collection
            .get::<PublishMirror>(backend.as_ref(), &ctx.cipher, &id)
            .await?
        {
            mirrors.push((mirror, etag));
        }
    }
    mirrors.sort_by(|(a, _), (b, _)| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    Ok(mirrors)
}

/// Ids of deleted mirrors whose run log the bucket still holds, sorted:
/// what [`delete`] on one of them retries.
pub async fn orphaned_logs(ctx: &AppContext, uid: &Uid) -> Result<Vec<String>> {
    let backend = ctx.backend();
    // Logs first: a mirror created in between then has its record listed, and
    // its new log can't pass for one left behind.
    let mut ids = log::log_collection(uid).list_names(backend.as_ref()).await?;
    let mirrors: BTreeSet<String> = publish_mirrors_collection(uid)
        .list_names(backend.as_ref())
        .await?
        .into_iter()
        .collect();
    ids.retain(|id| !mirrors.contains(id));
    ids.sort();
    Ok(ids)
}

/// Ids of deleted mirrors with archived copies still in the bucket, both
/// tokens included: what [`delete`] on one of them purges.
///
/// # Errors
///
/// A bucket error.
pub async fn unforgotten_copies(ctx: &AppContext, uid: &Uid) -> Result<BTreeSet<String>> {
    let collection = publish_mirrors_collection(uid);
    let deleted = collection.list_deleted_names(ctx.backend().as_ref()).await?;
    Ok(deleted.into_iter().collect())
}

/// In the chain of an error of [`delete`] that did delete the mirror. Look for
/// it with `anyhow::Error::is`: whoever asked has to audit the deletion all the
/// same.
#[derive(Debug)]
pub struct DeletedIncompletely;

impl std::fmt::Display for DeletedIncompletely {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the publish mirror is deleted, but something of it, or of one deleted before, is still in the bucket",
        )
    }
}

/// Deletes the mirror and its run log; what it already published stays on
/// the public remote. The copies s3db archives of a deleted mirror record,
/// both tokens included, are forgotten too: this mirror's and those any
/// earlier deletion in the repo left behind.
///
/// # Errors
///
/// Fails if the bucket refuses the delete; a mirror that is already gone is
/// not an error. Also fails, with the mirror already deleted, when archived
/// copies are still in the bucket after their purge: they hold live
/// credentials, so the user has to learn the deletion didn't finish. The same
/// when the bucket keeps the run log; deleting the mirror again retries both.
/// Every failure after the delete carries [`DeletedIncompletely`].
pub async fn delete(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<()> {
    let backend = ctx.backend();
    let collection = publish_mirrors_collection(uid);
    collection
        .delete(backend.as_ref(), &ctx.cipher, mirror_id)
        .await
        .context("couldn't delete the publish mirror, it is still configured")?;
    // Before what may fail below: the mirror is gone whatever happens there,
    // and the sweep would go on visiting the repo for it.
    crate::domain::refresh_mirrors_enabled_index(ctx, uid)
        .await
        .context(DeletedIncompletely)?;
    let log_deleted = log::delete(ctx, uid, mirror_id).await;
    forget_deleted_history(backend.as_ref(), &collection)
        .await
        .context(DeletedIncompletely)
        .context(
            "the publish mirror is deleted, but a sealed copy of its tokens, or of those of one deleted before, \
             is still in the bucket",
        )?;
    log_deleted
        .context(DeletedIncompletely)
        .context("the publish mirror is deleted, but its run log is still in the bucket")
}

/// The host gate (`docs/publish-mirror-concept.md` §5): the same instance
/// allowlist and the same rule as an external mirror.
async fn check_host_allowed(ctx: &AppContext, remote_url: &str) -> Result<()> {
    crate::validate::check_host_allowed(remote_url, &allowed_hosts(ctx).await?).map_err(Unwritten::from_check)
}

async fn allowed_hosts(ctx: &AppContext) -> Result<Vec<String>> {
    let (settings, _etag) =
        gitquarry_core::storage::settings::get_settings(ctx.latest_backend().as_ref(), &ctx.cipher).await?;
    Ok(crate::validate::effective_allowed_hosts(&settings))
}
