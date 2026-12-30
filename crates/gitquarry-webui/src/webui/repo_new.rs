//! `/_new`: creates an empty repo — an empty `refs.json` manifest plus an
//! initial `.conf/config.json` — so `git push` afterward fills in refs the
//! normal way, same as pushing to a repo that doesn't exist yet already
//! does implicitly. The repo's folder (and `owner`) is either the creator's
//! own username or an existing [`gitquarry_core::auth::entities::Group`] — never a
//! free-text namespace: [`crate::auth::web::profile`] reads `owner` back to list "this
//! user/group's repos", so it has to name something real. Anyone signed in
//! creates in their own namespace and in the groups they own, themselves or
//! through one it is inside, the same places a fork may go to; an instance
//! admin in any ([`domain::repo::new_repo_owner`]).

use super::{
    AppError, Flash, State_, csrf_field, effective_locale, layout_for_viewer, render_flash, require_csrf, url_encode,
};
use crate::auth::web::groups::manageable_group_names;
use crate::auth::web::login;
use crate::settings::web::require_admin;
use crate::webui::PreEscaped;
use crate::webui::guards::session_guard;
use crate::webui::repo::can_view_repo;
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::User;
use gitquarry_core::domain;
use gitquarry_core::repo_quota;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::remote::{AccessLost, WriteGuard};
use gitquarry_core::storage::uid::Uid;
use maud::{Html, html};
use std::sync::Arc;

/// Whoever is signed in. The repo's folder is always the creator's own username
/// or an existing group, so there has to be one: with nobody, `require_admin`
/// answers where to sign in, or lets the first boot through, before any login is
/// configured, which can name neither.
async fn creator(ctx: &AppContext, headers: &HeaderMap) -> Result<User, Box<Response>> {
    if let Some(me) = login::current_user(ctx, headers).await {
        return Ok(me);
    }
    Err(Box::new(match require_admin(ctx, headers, "/_new").await {
        Some(resp) => resp,
        None => no_session_page(ctx, headers).await,
    }))
}

/// The groups `me` may create in, for the form to offer.
async fn group_names(ctx: &AppContext, me: &User) -> anyhow::Result<Vec<String>> {
    if me.is_admin {
        return access::list_group_names(ctx.backend().as_ref()).await;
    }
    let groups = group::visible_groups(ctx, me).await?.items;
    let names = manageable_group_names(&groups, &me.uid, me.is_admin);
    Ok(names.into_iter().map(str::to_string).collect())
}

pub(crate) async fn handler_new_get(State(ctx): State_, headers: HeaderMap) -> Result<Response, AppError> {
    let me = match creator(&ctx, &headers).await {
        Ok(me) => me,
        Err(resp) => return Ok(*resp),
    };
    let group_names = group_names(&ctx, &me).await?;
    let topnav = login::topnav(&ctx, &headers).await;
    let locale = effective_locale(&ctx, &headers).await;
    let body = render_new_form(&me.username, &group_names, &csrf_field(&headers), None, locale).into_string();
    Ok(
        axum::response::Html(layout_for_viewer(&ctx, &headers, "new repo", "", &body, &topnav, locale).await)
            .into_response(),
    )
}

#[derive(serde::Deserialize)]
pub(crate) struct NewRepoForm {
    /// The creator's own username, or the name of a group they may create in —
    /// asked again in [`handler_new_post`], never trusted as-is:
    /// it's a `<select>` in the rendered form, but nothing stops a crafted
    /// POST from naming an arbitrary namespace otherwise.
    namespace: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    visibility: String,
    /// Full name of an existing [`gitquarry_core::storage::entities::RepoConfig::is_template`]
    /// repo to copy from instead of creating empty — blank means the plain
    /// empty-repo path. When set, `description`/`visibility` above are
    /// ignored: the new repo inherits both from the template, same as
    /// [`domain::repo::fork`] doesn't let the forker override them either.
    #[serde(default)]
    template: String,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_new_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<NewRepoForm>,
) -> Result<Response, AppError> {
    let me = match creator(&ctx, &headers).await {
        Ok(me) => me,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;

    let namespace = form.namespace.trim();
    let Some(owner) = domain::repo::new_repo_owner(&ctx, &me, namespace).await? else {
        return error_page(&ctx, &headers, &me, "invalid namespace.").await;
    };

    let locale = effective_locale(&ctx, &headers).await;
    let (display_name, name) = match domain::repo::new_repo_name(namespace, &form.name, locale) {
        Ok(names) => names,
        Err(e) => {
            return error_page(&ctx, &headers, &me, &e.to_string()).await;
        }
    };
    let template = form.template.trim();
    let source = if template.is_empty() {
        None
    } else {
        const NOT_FOUND: &str = "template repo not found.";
        let Some(source) = ctx.resolve_repo(template).await? else {
            return error_page(&ctx, &headers, &me, NOT_FOUND).await;
        };
        let (config, _etag) = source.remote.get_repo_config().await?;
        // Or a copy would be a way to read a repo they can't see.
        if !can_view_repo(&ctx, &headers, template, &config).await? {
            return error_page(&ctx, &headers, &me, NOT_FOUND).await;
        }
        if config.deleted_at.is_some() {
            let refusal = gitquarry_i18n::shared::repo::repo_is_deleted(locale, template);
            return error_page(&ctx, &headers, &me, &refusal).await;
        }
        let guard = template_guard(&ctx, &headers, &me, &source.uid, namespace, &owner);
        Some(ResolvedRepo {
            uid: source.uid,
            remote: source.remote.guarded_by(guard),
        })
    };
    let from_template = source.is_some();
    let visibility = match form.visibility.as_str() {
        "limited" => Visibility::Limited,
        "private" => Visibility::Private,
        "unlisted" => Visibility::Unlisted,
        _ => Visibility::Public,
    };
    // Unchecked with a template, because the new repo takes the template's own.
    let description = match gitquarry_core::validate::validate_repo_description(&form.description) {
        Ok(description) => description,
        Err(_) if from_template => None,
        Err(e) => {
            return error_page(&ctx, &headers, &me, &e.to_string()).await;
        }
    };
    let location = format!("/{}", url_encode(&name));
    // To its end even if this browser leaves: a create cut half-way leaves
    // objects that nothing removes, and a finished one must be audited.
    let shutdown = ctx.shutdown.clone();
    let created = shutdown
        .run_to_end({
            let (ctx, me) = (Arc::clone(&ctx), me.clone());
            async move {
                let display_name = Some(display_name);
                let username = me.username.as_str();
                let create = async {
                    match source {
                        None => {
                            domain::repo::create(&ctx, &name, display_name, Some(owner), description, visibility).await
                        }
                        Some(source) => {
                            domain::repo::create_from_template(
                                &ctx,
                                &source,
                                &name,
                                display_name,
                                owner,
                                username,
                                locale,
                            )
                            .await
                        }
                    }
                };
                let created = repo_quota::exempt_if(me.is_admin, create).await?;
                if created.is_some() {
                    gitquarry_core::storage::audit::record(
                        ctx.backend().as_ref(),
                        &ctx.cipher,
                        username,
                        "repo.create",
                        &name,
                        None,
                    )
                    .await;
                }
                anyhow::Ok(created)
            }
        })
        .await?;
    let refusal = match created {
        Ok(Some(_)) => return Ok(Redirect::to(&location).into_response()),
        Ok(None) => "a repo with that name already exists.".to_string(),
        Err(e) if e.is::<AccessLost>() => return Err(e.into()),
        Err(e) => match super::fork::copy_refusal(&e, locale) {
            Some(refusal) => refusal,
            None if from_template => e.to_string(),
            None => return Err(e.into()),
        },
    };
    error_page(&ctx, &headers, &me, &refusal).await
}

/// Whether `me` may still see `source` and create a repo for `owner`: asked once
/// the template is copied, before the new repo shows it.
fn template_guard(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    me: &User,
    source: &Uid,
    namespace: &str,
    owner: &OwnerRef,
) -> WriteGuard {
    let asked = Arc::new((headers.clone(), source.clone(), namespace.to_string(), owner.clone()));
    session_guard(ctx, headers, me, move |ctx, me| {
        let asked = Arc::clone(&asked);
        async move {
            let (headers, source, namespace, owner) = asked.as_ref();
            let config = ctx.remote_for_uid(source).find_repo_config().await?;
            let (config, _etag) = config
                .filter(|(config, _etag)| config.deleted_at.is_none())
                .ok_or(AccessLost::Repo)?;
            let seen = can_view_repo(&ctx, headers, &config.full_name, &config).await;
            if !seen.map_err(AppError::into_cause)? {
                return Err(AccessLost::Repo.into());
            }
            if domain::repo::new_repo_owner(&ctx, &me, namespace).await?.as_ref() != Some(owner) {
                return Err(AccessLost::Permission.into());
            }
            Ok(())
        }
    })
}

async fn no_session_page(ctx: &gitquarry_core::app::AppContext, headers: &HeaderMap) -> Response {
    let topnav = login::topnav(ctx, headers).await;
    let locale = effective_locale(ctx, headers).await;
    let message = gitquarry_i18n::web::repo_new::repo_new_no_session_error(locale);
    axum::response::Html(
        layout_for_viewer(
            ctx,
            headers,
            "new repo",
            "",
            &render_flash(Some(Flash::Err(&message)), locale),
            &topnav,
            locale,
        )
        .await,
    )
    .into_response()
}

async fn error_page(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    me: &User,
    message: &str,
) -> Result<Response, AppError> {
    let group_names = group_names(ctx, me).await?;
    let locale = effective_locale(ctx, headers).await;
    let content = render_new_form(
        &me.username,
        &group_names,
        &csrf_field(headers),
        Some(Flash::Err(message)),
        locale,
    );
    let topnav = login::topnav(ctx, headers).await;
    let body = content.into_string();
    let page = layout_for_viewer(ctx, headers, "new repo", "", &body, &topnav, locale).await;
    Ok(axum::response::Html(page).into_response())
}

fn render_new_form(
    username: &str,
    group_names: &[String],
    csrf: &str,
    message: Option<Flash>,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::repo_new::*;
    html! {
      div id="new-repo-body" {
        h3 { (repo_new_heading(locale)) }
        p class="muted" { (repo_new_intro(locale)) }
        (PreEscaped(render_flash(message, locale)))
        // Plain, not `data-async`: a successful create redirects to the new
        // repo's own page (`handler_new_post`'s `Redirect::to`), a real
        // navigation a `data-async` submit can't do -- `fetch()` follows
        // that redirect transparently and hands the JS side the *new repo
        // page's* full HTML, which it would then try to graft into
        // `#new-repo-body` as if it were a fragment. A validation error
        // still re-renders the whole page (`error_page`'s plain branch)
        // instead of swapping a fragment in place, so an F5 afterward can
        // warn about resubmitting -- an accepted trade for a create that
        // actually lands on the repo it just made.
        div class="card card-pad" {
        form method="post" action="/_new" class="form-grid" {
            (PreEscaped(csrf))
            div class="field" {
                label for="new-repo-namespace" { (repo_new_namespace_label(locale)) }
                select name="namespace" id="new-repo-namespace" {
                    option value=(username) { (username) (repo_new_me_suffix(locale)) }
                    @for group_name in group_names {
                        option value=(group_name) { (group_name) }
                    }
                }
            }
            div class="field" {
                label for="new-repo-name" { (repo_new_name_label(locale)) }
                input name="name" size="40" placeholder=(repo_new_name_placeholder(locale)) required autofocus id="new-repo-name";
                span class="hint" { (repo_new_name_hint(locale)) }
            }
            div class="field wide" {
                label for="new-repo-description" { (repo_new_description_label(locale)) }
                input name="description" size="60" id="new-repo-description";
            }
            div class="field" {
                label for="new-repo-visibility" { (repo_new_visibility_label(locale)) }
                select name="visibility" id="new-repo-visibility" {
                    option value="public" { (repo_new_visibility_public(locale)) }
                    option value="limited" { (repo_new_visibility_limited(locale)) }
                    option value="private" { (repo_new_visibility_private(locale)) }
                    option value="unlisted" { (repo_new_visibility_unlisted(locale)) }
                }
                span class="hint" { (repo_new_visibility_unlisted_hint(locale)) }
            }
            div class="field" {
                label for="new-repo-template" { (repo_new_template_label(locale)) }
                input name="template" size="40" placeholder=(repo_new_template_placeholder(locale)) id="new-repo-template";
            }
            p class="wide" { button type="submit" { (repo_new_create_button(locale)) } }
        }
        }
      }
    }
}
