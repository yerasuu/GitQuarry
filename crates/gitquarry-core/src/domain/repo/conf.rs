//! Writes to a repo's own settings and to the grants on it.

use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::auth::entities::{Permission, User};
use crate::domain::tracker_catalogues;
use crate::storage::entities::{Label, OwnerRef, RepoConfig, Visibility};
use crate::storage::uid::Uid;
use crate::storage::{self, Cas};
use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;

/// `description`/`owner`/`visibility`/`archived`/`is_template` — the
/// settings-tab general form. Everything else on `RepoConfig` (topics,
/// protections, counters, identity) carries over untouched.
pub struct ConfPatch {
    pub description: Option<String>,
    pub owner: Option<OwnerRef>,
    pub visibility: Visibility,
    pub archived: bool,
    pub is_template: bool,
}

/// Re-reads the etag right before writing so a concurrent edit CAS-fails
/// instead of being silently overwritten. The second half of the return is
/// the `repo.set_conf` audit detail when `patch` actually differs from what
/// was already stored, `None` when it doesn't — a resubmit of an unchanged
/// form still writes (same CAS-freshness reasoning as any other save) but
/// isn't real activity, so its callers skip the audit-log entry for it
/// (`activity`'s own repo-activity feed would otherwise be mostly "saved
/// general settings" noise from people just reopening and resaving the
/// form). The web UI and the API record the same detail, so a visibility
/// flip reads the same whichever made it.
pub async fn set_conf(ctx: &AppContext, resolved: &ResolvedRepo, patch: ConfPatch) -> Result<(Cas, Option<String>)> {
    let (current, etag) = resolved.remote.get_repo_config().await?;
    set_conf_over(ctx, resolved, current, etag.as_deref(), patch).await
}

/// [`set_conf`] over a config the caller already read with its `etag`: a
/// write since that read CAS-fails, so a caller that decided `patch` (or
/// checked a client's `If-Match`) against `current` never lands it on a
/// newer config.
pub async fn set_conf_over(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current: RepoConfig,
    etag: Option<&str>,
    patch: ConfPatch,
) -> Result<(Cas, Option<String>)> {
    let old_owner = current.owner.clone();
    let description_changed = patch.description != current.description;
    let changed = description_changed
        || patch.owner != current.owner
        || patch.visibility != current.visibility
        || patch.archived != current.archived
        || patch.is_template != current.is_template;
    let visibility = if patch.visibility == current.visibility {
        patch.visibility.to_string()
    } else {
        format!("{}->{}", current.visibility, patch.visibility)
    };
    let detail = changed.then(|| {
        format!(
            "visibility={visibility} archived={} is_template={} description_changed={description_changed}",
            patch.archived, patch.is_template
        )
    });
    let config = RepoConfig {
        description: patch.description,
        owner: patch.owner,
        visibility: patch.visibility,
        archived: patch.archived,
        is_template: patch.is_template,
        ..current
    };
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag,
        &ctx.cipher,
    )
    .await?;
    if cas == Cas::Ok {
        if old_owner != config.owner {
            if let Some(old) = &old_owner {
                storage::settings::remove_owner_index(ctx.backend().as_ref(), &ctx.cipher, old, &resolved.uid).await;
            }
            if let Some(new) = &config.owner {
                storage::settings::add_owner_index(ctx.backend().as_ref(), &ctx.cipher, new, &resolved.uid).await;
            }
        }
        storage::settings::set_visible_index(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &resolved.uid,
            config.visibility.is_listed(),
        )
        .await;
    }
    Ok((cas, detail))
}

pub(super) fn normalize_topic(raw: &str) -> Option<String> {
    let normalized: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(32)
        .collect();
    (!normalized.is_empty()).then_some(normalized)
}

/// Topics are cosmetic (discovery/categorization), so unlike
/// `set_protected_branches`/`set_protected_tags` there's nothing to
/// validate against — instead each one gets normalized to lowercase
/// `[a-z0-9-]`, capped at 32 chars, so it's always safe to drop straight
/// into a `?q=` link on the index page without extra escaping there. A
/// token that normalizes to nothing (e.g. all punctuation) is just
/// dropped, not an error — this is a convenience field, not one worth
/// rejecting typos on.
pub async fn set_topics(ctx: &AppContext, resolved: &ResolvedRepo, raw_csv: &str) -> Result<(Cas, BTreeSet<String>)> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    let topics: BTreeSet<String> = raw_csv.split(',').filter_map(normalize_topic).collect();
    config.topics = topics.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, topics))
}

/// Parses `"name:#color, name:#color, ..."`, hard-validating each color via
/// [`crate::validate::validate_hex_color`] — unlike [`normalize_topic`],
/// which silently drops a bad token, this bails on the first malformed
/// entry and names it: a broken color isn't cosmetic, it breaks the label
/// pill's rendering outright. A duplicate name (case-sensitive) just keeps
/// the last one, same "last write wins" a plain form re-submit would give
/// either way.
fn parse_labels_csv(raw_csv: &str) -> Result<Vec<Label>> {
    let mut by_name: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for entry in raw_csv.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let Some((name, color)) = entry.rsplit_once(':') else {
            bail!("invalid label entry (expected name:#color): {entry}");
        };
        let name = name.trim();
        let color = color.trim();
        if name.is_empty() {
            bail!("invalid label entry (empty name): {entry}");
        }
        crate::validate::validate_hex_color(color)?;
        by_name.insert(name.to_string(), color.to_string());
    }
    Ok(by_name.into_iter().map(|(name, color)| Label { name, color }).collect())
}

/// Replaces the repo's whole label vocabulary in one CAS write — same
/// single-attempt, full-replace shape as [`set_topics`], parsing via
/// [`parse_labels_csv`]. Bounded as the API's list is
/// ([`tracker_catalogues::check_label_bounds`]): every label is in each issue form.
pub async fn set_labels(ctx: &AppContext, resolved: &ResolvedRepo, raw_csv: &str) -> Result<(Cas, Vec<Label>)> {
    let labels = parse_labels_csv(raw_csv)?;

    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    if let Err(reason) = tracker_catalogues::check_label_bounds(&config.labels, &labels) {
        bail!("invalid labels: {reason}");
    }
    config.labels = labels.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, labels))
}

/// `value: None` turns the feature off for this repo (the default); `Some`
/// is validated with `mirror::gc::parse_size` up front, same as
/// `settings::web`'s global `mirrors_max_size` field, so a typo shows up as
/// a form error instead of silently never rejecting anything. Enforcement
/// is `mirror::hook::run_pre_receive_hook`, not here — this only validates
/// and stores the string.
pub async fn set_lfs_max_blob_size(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    value: Option<String>,
) -> Result<(Cas, Option<String>)> {
    if let Some(raw) = &value {
        crate::mirror::gc::parse_size(raw)?;
    }
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    config.lfs_max_blob_size = value.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, value))
}

pub async fn set_close_issues_on(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    value: storage::entities::CloseIssuesOn,
) -> Result<Cas> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    config.close_issues_on = value;
    storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
}

/// Sets (or, `perm: None`, clears) one user's explicit `Permission` for
/// `repo_uid`, leaving every other repo in their `repos` map and every
/// other user untouched — unlike `auth::domain::user`'s bulk repo-field parser,
/// this only ever touches the one (user, repo) cell a permission-grid row
/// represents. `Err` if `username` doesn't name an existing user. A caller
/// passing on a name a non-admin typed must check it with
/// `auth::domain::user::check_named_user` first.
pub async fn set_permission(
    ctx: &AppContext,
    repo_uid: &Uid,
    username: &str,
    perm: Option<Permission>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (user, etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?;
    let user = user.with_context(|| gitquarry_i18n::shared::auth::user_not_found(locale, username))?;
    store_permission(ctx, repo_uid, user, etag.as_deref(), perm).await
}

/// [`set_permission`] over the account `user` read at `etag`, for a caller that
/// decided by what it held then.
pub(crate) async fn store_permission(
    ctx: &AppContext,
    repo_uid: &Uid,
    mut user: User,
    etag: Option<&str>,
    perm: Option<Permission>,
) -> Result<Cas> {
    match perm {
        Some(p) => {
            user.repos.insert(repo_uid.clone(), p);
        }
        None => {
            user.repos.remove(repo_uid);
        }
    }
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag).await?;
    if cas == Cas::Ok {
        match perm {
            Some(_) => {
                access::add_repo_permission_index(ctx.backend().as_ref(), &ctx.cipher, repo_uid, &user.uid).await
            }
            None => {
                access::remove_repo_permission_index(ctx.backend().as_ref(), &ctx.cipher, repo_uid, &user.uid).await
            }
        }
    }
    Ok(cas)
}
