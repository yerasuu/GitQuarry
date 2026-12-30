//! Relocating a repo to a new namespace/name.

use super::{FormChrome, RepoConfForm};
use crate::auth::web::reauth;
use crate::webui::PreEscaped;
use crate::webui::guards::session_guard;
use crate::webui::{AppError, repo_link};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::User;
use gitquarry_core::domain;
use gitquarry_core::domain::repo_batch::{self, BatchAction, ItemOutcome};
use gitquarry_core::domain::repo_select::Selector;
use gitquarry_core::repo_quota;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::storage::remote::{AccessLost, WriteGuard};
use gitquarry_core::unwritten::Unwritten;
use gitquarry_core::validate;
use gitquarry_wire::without_contents;
use maud::{Html, html};
use std::sync::Arc;

/// Relocates the repo — since physical storage is keyed by `resolved.uid`,
/// not by its display name, this is a pure metadata update: claim
/// `new_name` in the repo-name index for the *same* uid, rewrite
/// `full_name`/`owner` on the *same* `RepoConfig` object, release the old
/// name claim. No git data moves, nothing gets re-encrypted — unlike a
/// fork's `copy_all_to` (a genuine duplication), a rename has no reason to
/// touch a single pack. Confirmed by typing the repo's current full name,
/// same friction as deleting it: still the same order of risk even though
/// it's now cheap, because getting the destination namespace wrong is just
/// as easy to fat-finger as before. `description`/`visibility` carry over
/// unchanged; the destination's `RepoConfig.owner` is set to
/// `new_namespace` regardless of what `owner` said before the move, so it
/// never disagrees with where the repo now lives.
/// A move to another namespace also needs `me` to be allowed to take the
/// repo out of its current one ([`domain::repo::can_move_out_of`]: the
/// `Owner` tier the caller already required on the repo is not enough) and
/// to put it in the new one ([`domain::repo::transfer_target`]), checked in
/// that order. `me` is `None` only for the bootstrap-grant
/// holder, who acts as the operator, so any existing namespace is fine.
/// `Ok(Err(msg))` for a rejected move (bad confirm text, a namespace `me`
/// may not use or that doesn't exist, same-repo destination, name already
/// taken) — the caller folds that into
/// `FlashOutcome::Invalid` and re-renders the settings page instead of
/// losing it to the generic error page. `Err(AppError)` stays reserved for
/// truly exceptional failures (backend/storage errors from `?` below).
///
/// Audits the move itself, because one whose names couldn't be settled is a
/// move too and is answered with a message like a rejected one.
///
/// With `drop_grants`, the permissions users were given on the repo are then
/// removed as `gitquarry repos move --drop-grants` removes them, and only
/// from a repo whose move succeeded.
///
/// Whoever does it confirms who they are, also to rename it in its namespace.
pub(super) async fn move_repo(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    me: Option<&User>,
    resolved: &ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    locale: gitquarry_i18n::Locale,
) -> Result<Result<String, String>, AppError> {
    if form.confirm_name.trim() != name {
        return Ok(Err(gitquarry_i18n::shared::repo::type_name_to_confirm_move(
            locale, name,
        )));
    }
    let new_namespace = form.new_namespace.trim();
    let current_namespace = name.rsplit_once('/').map(|(ns, _)| ns);
    let new_owner = match me {
        // A rename inside the repo's own namespace keeps its owner, which a
        // repo-level `Owner` may not manage (a group repo granted to them).
        Some(me) if current_namespace != Some(new_namespace) => {
            let source = current_namespace.unwrap_or(name);
            if !domain::repo::can_move_out_of(ctx, me, source).await? {
                return Ok(Err(gitquarry_i18n::shared::repo::move_out_not_allowed(locale, source)));
            }
            domain::repo::transfer_target(ctx, me, new_namespace).await?
        }
        _ => domain::repo::resolve_owner_ref(ctx, new_namespace).await?,
    };
    let Some(new_owner) = new_owner else {
        return Ok(Err(gitquarry_i18n::shared::repo::move_target_not_allowed(
            locale,
            new_namespace,
        )));
    };
    let new_display_name = match validate::validate_repo_display_name(&form.new_local_name) {
        Ok(n) => n,
        Err(e) => return Ok(Err(e.to_string())),
    };
    let Some(slug) = domain::repo::slugify_repo_name(&new_display_name) else {
        return Ok(Err(gitquarry_i18n::shared::repo::repo_name_needs_alnum(locale)));
    };
    let new_name = match validate::sanitize_path(&format!("{new_namespace}/{slug}")) {
        Ok(new_name) => new_name,
        Err(e) => return Ok(Err(e.to_string())),
    };
    if new_name == name {
        return Ok(Err(gitquarry_i18n::shared::repo::destination_is_same_repo(locale)));
    }

    // A repo already under the namespace is in such a plan only for its
    // grants, so planning it after the rename yields exactly the removal.
    let drop = (form.drop_grants == "1").then(|| {
        let selector = Selector {
            uids: vec![resolved.uid.clone()],
            ..Selector::default()
        };
        let action = BatchAction::Move {
            namespace: new_namespace.to_string(),
            drop_grants: true,
        };
        (selector, action)
    });
    // Planning reads every user's record. One that can't be read would keep its
    // grant, so it refuses the move before anything is written.
    if let Some((selector, action)) = &drop {
        repo_batch::plan(ctx, selector, action)
            .await
            .map_err(anyhow::Error::new)?;
    }

    let confirmed = match reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
        Ok(confirmed) => confirmed,
        Err(message) => return Ok(Err(message)),
    };
    let guard = match me {
        Some(me) if current_namespace != Some(new_namespace) => {
            let source = current_namespace.unwrap_or(name);
            Some(transfer_guard(
                ctx,
                headers,
                me,
                resolved,
                (source, new_namespace),
                &new_owner,
            ))
        }
        _ => resolved.remote.write_guard().cloned(),
    };
    let rename = domain::repo::rename(
        ctx,
        resolved,
        name,
        &new_name,
        new_owner,
        Some(new_display_name),
        locale,
    );
    let rename = repo_quota::exempt_if(me.is_none_or(|me| me.is_admin), rename);
    let renamed = ctx.while_allowed(guard.as_ref(), rename).await?;
    let audited = match &renamed {
        Ok(renamed) => renamed.clone(),
        Err(e) => domain::repo::MoveUnsettled::of(e).map(|moved| format!("{new_name}{}", moved.audit_note())),
    };
    // A name that is taken doesn't count: the repo may have been moved there and
    // back to find out.
    let unwritten = renamed.as_ref().is_err_and(|e| e.is::<Unwritten>());
    confirmed.give_back_if(ctx, unwritten).await;
    let actor = me.map_or("", |me| me.username.as_str());
    if let Some(detail) = audited {
        audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            actor,
            "repo.move",
            name,
            Some(detail),
        )
        .await;
    }
    let moved = match renamed {
        Ok(Some(moved)) => moved,
        Ok(None) => {
            return Ok(Err(gitquarry_i18n::shared::repo::repo_already_exists_at(
                locale, &new_name,
            )));
        }
        Err(e) => return Ok(Err(e.to_string())),
    };
    if let Some((selector, action)) = &drop
        && let Err(e) = drop_grants(ctx, selector, action, actor).await
    {
        tracing::warn!(target: "gitquarry::webui", repo = %new_name, error = %without_contents(&e), "grants left after a move");
        return Ok(Err(gitquarry_i18n::web::repo_settings::move_grants_left(
            locale, &new_name,
        )));
    }
    Ok(Ok(moved))
}

/// `resolved`'s own guard, and that `me` may still take the repo from the first
/// namespace to the second, held by `new_owner` as when the move was decided.
fn transfer_guard(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    me: &User,
    resolved: &ResolvedRepo,
    (from, to): (&str, &str),
    new_owner: &OwnerRef,
) -> WriteGuard {
    let about = Arc::new((
        resolved.remote.write_guard().cloned(),
        from.to_owned(),
        to.to_owned(),
        new_owner.clone(),
    ));
    session_guard(ctx, headers, me, move |ctx, me| {
        let about = Arc::clone(&about);
        async move {
            let (repo_guard, from, to, new_owner) = about.as_ref();
            if let Some(repo_guard) = repo_guard {
                repo_guard.check().await?;
            }
            if !domain::repo::can_move_out_of(&ctx, &me, from).await?
                || domain::repo::transfer_target(&ctx, &me, to).await?.as_ref() != Some(new_owner)
            {
                return Err(AccessLost::Permission.into());
            }
            Ok(())
        }
    })
}

async fn drop_grants(ctx: &AppContext, selector: &Selector, action: &BatchAction, actor: &str) -> anyhow::Result<()> {
    let plan = repo_batch::plan(ctx, selector, action).await?;
    let report = repo_batch::apply(ctx, selector, action, &plan.digest, actor).await?;
    if let Some(left) = report.results.iter().find(|r| r.outcome != ItemOutcome::Applied) {
        anyhow::bail!("{:?}", left.outcome);
    }
    Ok(())
}

/// The usernames and group names the move form offers, already cut down to
/// what [`domain::repo::transfer_target`] would accept for the actor, so the
/// list doesn't reveal namespaces the submit would refuse anyway.
pub(crate) struct MoveTargets {
    users: Vec<String>,
    groups: Vec<String>,
}

impl MoveTargets {
    /// `me` is `None` for the bootstrap-grant holder (operator), who keeps
    /// the full list. The repo's own namespace is always kept: a rename
    /// inside it is allowed to a repo-level `Owner` who manages nothing there,
    /// and it is the only one such an actor gets, since they may not take
    /// the repo out of it ([`domain::repo::can_move_out_of`]).
    ///
    /// # Errors
    ///
    /// Storage failures reading the actor's group memberships.
    pub(crate) async fn for_actor(
        ctx: &AppContext,
        me: Option<&User>,
        repo_name: &str,
        users: &[User],
        group_names: &[String],
    ) -> anyhow::Result<Self> {
        let current = repo_name.rsplit_once('/').map(|(ns, _)| ns);
        let Some(me) = me.filter(|m| !m.is_admin) else {
            return Ok(Self {
                users: users.iter().map(|u| u.username.clone()).collect(),
                groups: group_names.to_vec(),
            });
        };
        // `Owner` anywhere up a group's name chain manages it, so direct
        // `Owner` memberships cover their subgroups by name prefix without
        // reading each group's ancestors.
        let owned: Vec<String> =
            gitquarry_core::auth::access::list_groups_for_user(ctx.backend().as_ref(), &ctx.cipher, &me.uid)
                .await?
                .into_iter()
                .filter(|g| g.role_of(&me.uid) >= Some(gitquarry_core::auth::entities::Permission::Owner))
                .map(|g| g.name)
                .collect();
        let may_leave = domain::repo::can_move_out_of(ctx, me, current.unwrap_or(repo_name)).await?;
        let managed = |g: &str| {
            Some(g) == current
                || (may_leave
                    && owned
                        .iter()
                        .any(|o| g == o || g.strip_prefix(o.as_str()).is_some_and(|rest| rest.starts_with('/'))))
        };
        Ok(Self {
            users: users
                .iter()
                .map(|u| u.username.as_str())
                .filter(|u| (may_leave && *u == me.username) || Some(*u) == current)
                .map(str::to_owned)
                .collect(),
            groups: group_names.iter().filter(|g| managed(g)).cloned().collect(),
        })
    }
}

/// Same `<option>` list of existing usernames/groups the owner-transfer
/// field in `general::render_repo_conf_form` uses, minus the "(none)"
/// option — the move destination always has to be a real namespace, never
/// unset.
fn namespace_options(targets: &MoveTargets, selected: Option<&str>) -> Html {
    html! {
        @for name in targets.users.iter().chain(&targets.groups) {
            option value=(name) selected[selected == Some(name.as_str())] { (name) }
        }
    }
}

/// Same order of risk as `danger_zone::render_delete_repo_form` (every
/// existing clone URL for the old path stops working), same confirmation-
/// by-typing-the-name friction.
pub(super) fn render_move_repo_form(
    repo_name: &str,
    targets: &MoveTargets,
    retry: Option<&RepoConfForm>,
    forms: FormChrome<'_>,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let FormChrome { csrf, confirm, locale } = forms;
    let new_namespace = retry.map(|f| f.new_namespace.as_str());
    let new_local_name = retry.map_or("", |f| f.new_local_name.as_str());
    let confirm_name = retry.map_or("", |f| f.confirm_name.as_str());
    let drop_grants = retry.is_some_and(|f| f.drop_grants == "1");
    html! {
        section class="card card-pad settings-section" {
        h3 { (t::move_repo_heading(locale)) }
        p class="muted" {
            (t::move_repo_prose_intro(locale))
            (t::type_full_name_prefix(locale)) code { (repo_name) } (t::to_confirm_suffix(locale))
        }
        form method="post" action=(repo_link(repo_name, "settings", "").to_string()) {
            (PreEscaped(csrf))
            input type="hidden" name="conf_action" value="move_repo";
            div class="field" {
                label for="move-namespace" { (t::new_namespace_label(locale)) }
                select name="new_namespace" id="move-namespace" { (namespace_options(targets, new_namespace)) }
            }
            div class="field" {
                label for="move-name" { (t::new_name_label(locale)) }
                input name="new_local_name" value=(new_local_name) required size="30" placeholder=(t::new_name_placeholder(locale)) id="move-name";
                span class="hint" { (t::new_name_hint(locale)) }
            }
            div class="field" {
                label {
                    input type="checkbox" name="drop_grants" value="1" checked[drop_grants];
                    " " (t::move_drop_grants_label(locale))
                }
            }
            div class="field" {
                label for="move-confirm" { (t::confirm_label(locale)) }
                input name="confirm_name" value=(confirm_name) required size="40" placeholder=(repo_name) id="move-confirm";
            }
            (confirm.field("move-reauth", locale))
            p { button type="submit" { (t::move_button(locale)) } }
        }
        }
    }
}
