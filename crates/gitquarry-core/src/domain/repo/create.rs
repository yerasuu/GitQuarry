//! Creating a repo and deriving its name.

use super::super::new_repo;
use super::rename::move_back;
use crate::app::{AppContext, ResolvedRepo};
use crate::crypto::Cipher;
use crate::repo_quota;
use crate::storage::entities::{OwnerRef, RepoConfig, Visibility};
use crate::storage::remote::{Manifest, Remote};
use crate::storage::uid::Uid;
use crate::storage::{self, Backend, Cas};
use crate::validate;
use anyhow::{Result, bail};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use std::sync::Arc;

/// The display name and full name of a new repo typed as `name` under
/// `namespace`: `name` checked by `validate::validate_repo_display_name`,
/// slugged by [`slugify_repo_name`], and the result checked by
/// `validate::sanitize_path`. Pure: nothing is looked up or claimed.
///
/// # Errors
///
/// A user-facing message for a name any of those refuse.
pub fn new_repo_name(namespace: &str, name: &str, locale: gitquarry_i18n::Locale) -> Result<(String, String)> {
    let display = validate::validate_repo_display_name(name)?;
    let Some(slug) = slugify_repo_name(&display) else {
        bail!("{}", gitquarry_i18n::shared::repo::repo_name_needs_alnum(locale));
    };
    let full_name = validate::sanitize_path(&format!("{namespace}/{slug}"))?;
    Ok((display, full_name))
}

/// Creates a brand-new repo: mints a uid, claims `full_name` in the
/// repo-name index, writes the initial `RepoConfig`, then an empty
/// manifest. `None` if `full_name` is already claimed by a live repo, or
/// another create took it over before this one finished.
///
/// **The single place a repo is ever created** — used by `/_new` (full
/// `description`/`visibility` from the form) and by `git::ssh`'s
/// implicit-create-on-first-push (`description: None`,
/// `visibility: Visibility::default()`). With no `owner` it is whoever has the
/// namespace now, so that only a repo in nobody's is stored with none: later on
/// the name alone can't tell whose it is. Before this
/// existed, ssh's implicit path called `AppContext::create_repo` directly
/// and never wrote a `RepoConfig` at all — a repo pushed into existence had
/// no `.conf/config.json`, so `full_name` came back empty from
/// `get_repo_config`'s default-on-404, and the repo showed up as a blank
/// row on `/` and `/_profile/<user>` (both list by `RepoConfig::full_name`
/// now). Routing every creation path through here closes that structurally
/// — there is no second place left to forget the config write.
///
/// # Errors
///
/// [`TooManyRepos`](crate::repo_quota::TooManyRepos), or a write failed, the
/// config's included: without it a private repo would be a public one with no
/// owner. Nothing of the repo is left then, and its name is free.
pub async fn create(
    ctx: &AppContext,
    full_name: &str,
    display_name: Option<String>,
    owner: Option<OwnerRef>,
    description: Option<String>,
    visibility: Visibility,
) -> Result<Option<ResolvedRepo>> {
    let created = create_counted(ctx, full_name, display_name, owner, description, visibility);
    repo_quota::within(ctx, full_name, Box::pin(created)).await
}

/// [`create`], once the repo counts for its account.
async fn create_counted(
    ctx: &AppContext,
    full_name: &str,
    display_name: Option<String>,
    owner: Option<OwnerRef>,
    description: Option<String>,
    visibility: Visibility,
) -> Result<Option<ResolvedRepo>> {
    let Some(_held) = ctx.names_in_creation.hold(full_name) else {
        return Ok(None);
    };
    let owner = match owner {
        Some(owner) => Some(owner),
        None => super::namespace_owner(ctx, full_name).await?,
    };
    let Some(resolved) = ctx.create_repo(full_name).await? else {
        return Ok(None);
    };
    let config = RepoConfig {
        uid: resolved.uid.clone(),
        full_name: full_name.to_string(),
        display_name,
        description,
        owner,
        visibility,
        created_at: Some(unix_secs()),
        ..Default::default()
    };
    let stored = new_repo::store(
        ctx,
        &resolved,
        &config,
        gitquarry_i18n::Locale::DEFAULT,
        std::future::ready(Ok(Manifest::default())),
    )
    .await?;
    Ok(stored.then_some(resolved))
}

const MAX_REPO_SLUG_LEN: usize = 100;

/// Derives a `sanitize_path`-safe local-name segment from a repo's free-text
/// `display_name` — unlike `normalize_topic`, case is preserved (a repo
/// slug isn't a search facet, no reason to force it lowercase) and the
/// result is meant to round-trip back through `sanitize_path` unchanged, not
/// just be safe to drop into a link. Characters already in
/// `sanitize_path`'s allowed set (`[A-Za-z0-9._~-]`) pass through; anything
/// else (spaces, symbols, non-ASCII) becomes `-`, runs of `-` collapse to
/// one, and leading/trailing `-`/`.` are trimmed (a leading `-` would
/// otherwise look like a flag to `sanitize_path`, and to `git` itself
/// downstream). `None` if nothing survives — a name that's pure emoji/CJK/
/// punctuation has no safe slug to offer; the caller treats that as a
/// rejected name, same as an empty one.
pub fn slugify_repo_name(display_name: &str) -> Option<String> {
    let mut out = String::with_capacity(display_name.len());
    let mut last_was_dash = false;
    for c in display_name.trim().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '~') {
            out.push(c);
            last_was_dash = false;
        } else if !last_was_dash {
            out.push('-');
            last_was_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.');
    let capped = trimmed.get(..trimmed.len().min(MAX_REPO_SLUG_LEN)).unwrap_or(trimmed);
    let capped = capped.trim_matches(|c| c == '-' || c == '.');
    (!capped.is_empty()).then(|| capped.to_string())
}

/// Best-effort backfill for a repo that predates `RepoConfig::display_name`
/// (or whose slug has otherwise drifted from it): the current `full_name`'s
/// local segment becomes the public `display_name` (preserved exactly, even
/// if it has characters `sanitize_path` would now reject), and a clean slug
/// is derived from it. Never propagates an error — a cosmetic migration
/// failing must never break the listing page that triggered it (same
/// fail-quiet spirit `webui::repo::list_visible_repos`'s own doc comment
/// already applies to privacy checks); a derived slug that another repo, a user
/// or a group holds just leaves `config` as it was, retried on the next load,
/// and a lost race answers the config the winner stored, since the name in
/// `config` may no longer open the repo.
///
/// Deliberately only called from the uid-based listing paths (home index,
/// profile, group pages) — not from `AppContext::resolve_repo` or any
/// ssh/http request path, since those resolve a repo by its *current*
/// `full_name` string, which a legacy repo with an invalid slug can never
/// again be reached by after `sanitize_path` tightened its charset. A
/// listing enumerates by uid instead, so it's the one place that can find
/// such a repo at all in order to fix it.
pub async fn backfill_slug(
    backend: Arc<dyn Backend>,
    cipher: Arc<Cipher>,
    uid: &Uid,
    config: RepoConfig,
    etag: Option<String>,
) -> RepoConfig {
    let (namespace, current_local) = config
        .full_name
        .rsplit_once('/')
        .unwrap_or(("", config.full_name.as_str()));
    if let Some(display_name) = &config.display_name
        && slugify_repo_name(display_name).as_deref() == Some(current_local)
    {
        return config;
    }
    let display_name = config.display_name.clone().unwrap_or_else(|| current_local.to_string());
    let Some(slug) = slugify_repo_name(&display_name) else {
        return config;
    };
    let namespace = namespace.to_string();

    if slug == current_local {
        // Path's already clean — only `display_name` was missing.
        let mut updated = config.clone();
        updated.display_name = Some(display_name);
        return match storage::settings::put_repo_config_stamped(
            backend.as_ref(),
            uid.as_str(),
            &updated,
            etag.as_deref(),
            &cipher,
        )
        .await
        {
            Ok((Cas::Ok, stored)) => stored,
            _ => reread_config(backend.as_ref(), &cipher, uid, config).await,
        };
    }

    let new_full_name = if namespace.is_empty() {
        slug
    } else {
        format!("{namespace}/{slug}")
    };
    if !matches!(
        crate::auth::access::namespace_reserved(backend.as_ref(), &cipher, &new_full_name).await,
        Ok(false)
    ) {
        return config;
    }
    let claimed = storage::settings::claim_repo_name_self_healing(backend.as_ref(), &cipher, &new_full_name, uid, {
        let backend = Arc::clone(&backend);
        let cipher = Arc::clone(&cipher);
        move |existing_uid| {
            let remote = Remote::new(
                Arc::clone(&backend),
                format!("{}/{existing_uid}", crate::storage::REPOS_PREFIX),
                Arc::clone(&cipher),
            );
            async move { remote.store().exists().await }
        }
    })
    .await;
    if !matches!(claimed, Ok(true)) {
        return config;
    }
    // A group made since the check above holds the same path.
    if !matches!(
        crate::auth::access::namespace_reserved_since(backend.as_ref(), &new_full_name).await,
        Ok(false)
    ) {
        storage::settings::try_release_unused_repo_name(backend.as_ref(), &cipher, &new_full_name, uid).await;
        return config;
    }

    let mut updated = config.clone();
    updated.full_name = new_full_name.clone();
    updated.display_name = Some(display_name);
    match storage::settings::put_repo_config_stamped(backend.as_ref(), uid.as_str(), &updated, etag.as_deref(), &cipher)
        .await
    {
        Ok((Cas::Ok, stored)) => {
            match storage::settings::confirm_repo_name(backend.as_ref(), &cipher, &new_full_name, uid).await {
                Ok(true) => {
                    storage::settings::try_release_unused_repo_name(backend.as_ref(), &cipher, &config.full_name, uid)
                        .await;
                    stored
                }
                Ok(false) => {
                    let undone = move_back(backend.as_ref(), &cipher, uid, &new_full_name, |current| {
                        current.full_name.clone_from(&config.full_name);
                        current.display_name.clone_from(&config.display_name);
                    })
                    .await;
                    if let Err(error) = undone {
                        tracing::warn!(
                            uid = uid.as_str(),
                            error = without_contents(&error),
                            "couldn't undo a slug backfill"
                        );
                    }
                    config
                }
                // The old name stays claimed: it may be the only one left.
                Err(error) => {
                    tracing::warn!(
                        uid = uid.as_str(),
                        error = without_contents(&error),
                        "couldn't confirm a backfilled slug"
                    );
                    stored
                }
            }
        }
        // Two listings loading at once both backfill, so the one that loses
        // must not release the slug the other just stored.
        _ => {
            storage::settings::try_release_unused_repo_name(backend.as_ref(), &cipher, &new_full_name, uid).await;
            reread_config(backend.as_ref(), &cipher, uid, config).await
        }
    }
}

/// `uid`'s config as stored now, or `read`, an earlier read of it, if it can't
/// be read again.
async fn reread_config(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, read: RepoConfig) -> RepoConfig {
    storage::settings::get_repo_config(backend, uid.as_str(), cipher)
        .await
        .map_or(read, |(current, _etag)| current)
}
