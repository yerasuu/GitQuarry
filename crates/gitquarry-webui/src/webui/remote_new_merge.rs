//! Opening a merge request on a linked peer: the `new_merge` view of
//! `/_remote/<peer>/<repo>` and the `POST /_remote_pulls/create` its form goes
//! to. `gitquarry-federation` makes the call, as it does for a comment, because
//! it keeps the credentials. Both branches have to be on the peer already.

use super::federation_proxy::{self, LOCALE_HEADER, USER_UID_HEADER};
use super::remote_repo::render_remote_header;
use super::repo::merges::{NewMergeFormValues, new_merge_form};
use super::{
    AppError, State_, effective_locale, layout_for_viewer, loopback_url, repo_link, require_csrf, require_login,
    url_encode,
};
use crate::auth::web::login;
use axum::body::Bytes;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use gitquarry_core::app::FederationLink;
use gitquarry_core::storage::audit;
use gitquarry_core::validate;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::remote_pulls as t;
use maud::{Markup, html};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

/// `can_open` is whether the viewer has a credential the peer may take: without
/// one the page says where to link it.
pub(super) fn render_new_remote_merge(
    peer_name: &str,
    repo_name: &str,
    can_open: bool,
    values: &NewMergeFormValues<'_>,
    headers: &HeaderMap,
    locale: Locale,
) -> Markup {
    if !can_open {
        return html! {
            p class="muted" {
                (t::link_credential_prompt_prefix(locale))
                a href="/_account/tokens" { (t::link_credential_prompt_link(locale)) }
                (t::link_credential_to_open_suffix(locale))
            }
        };
    }
    let hidden = html! {
        input type="hidden" name="peer" value=(peer_name);
        input type="hidden" name="repo" value=(repo_name);
        p class="muted wide" { (t::new_merge_branches_hint(locale)) }
    };
    new_merge_form("/_remote_pulls/create", &hidden, &[], values, headers, locale)
}

#[derive(Deserialize)]
pub(crate) struct NewRemoteMergeForm {
    #[serde(default)]
    csrf: String,
    peer: String,
    repo: String,
    #[serde(default)]
    source_repo: String,
    #[serde(default)]
    source_branch: String,
    #[serde(default)]
    target_branch: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
}

/// What federation is asked to open, checked.
#[derive(Serialize)]
struct NewRemoteMerge<'a> {
    peer: &'a str,
    repo: &'a str,
    source_repo: String,
    source_branch: &'a str,
    target_branch: &'a str,
    title: String,
    description: Cow<'a, str>,
}

impl<'a> NewRemoteMerge<'a> {
    /// The checks a local merge request gets, so that what the peer would refuse
    /// for its form isn't sent. An empty title is the peer's to fill in.
    fn checked(form: &'a NewRemoteMergeForm, repo: &'a str) -> anyhow::Result<Self> {
        let source_repo = match form.source_repo.trim() {
            "" => String::new(),
            name => validate::sanitize_path(name)?,
        };
        let (source_branch, target_branch) = (form.source_branch.trim(), form.target_branch.trim());
        validate::validate_rev(source_branch)?;
        validate::validate_rev(target_branch)?;
        let title = match form.title.trim() {
            "" => String::new(),
            title => validate::validate_issue_title(title)?,
        };
        let description = validate::normalize_newlines(&form.description);
        validate::validate_text_body(&description)?;
        Ok(Self {
            peer: &form.peer,
            repo,
            source_repo,
            source_branch,
            target_branch,
            title,
            description,
        })
    }
}

/// `POST /_remote_pulls/create`, for any logged-in user with a credential for
/// the peer. A refusal shows the form again with everything typed still in it.
/// An account over its rate of merge request views gets a 429.
pub(crate) async fn handler_create_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<NewRemoteMergeForm>,
) -> Result<Response, AppError> {
    let page = format!(
        "/_remote/{}/{}?view=new_merge",
        url_encode(&form.peer),
        url_encode(&form.repo)
    );
    let user = match require_login(&ctx, &headers, &page).await {
        Ok(user) => user,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let Some(federation) = &ctx.federation else {
        return Ok(federation_proxy::federation_unavailable());
    };
    let locale = effective_locale(&ctx, &headers).await;
    // As for a comment: whatever the form names, before looking at it.
    if !ctx.remote_merges_rate_limiter.check_authenticated(&user.username) {
        return Ok(AppError::over_rate_limit(locale));
    }
    let repo = validate::sanitize_path(&form.repo).map_err(AppError::bad_request)?;
    let link_name = format!("_remote/{}/{repo}", form.peer);

    let opened = match NewRemoteMerge::checked(&form, &repo) {
        Ok(new) => ask_federation(federation, &new, &user.uid.to_string(), locale).await,
        Err(e) => Err(e.to_string()),
    };
    let refusal = match opened {
        Ok(number) => {
            audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                &user.username,
                "merge_request.create",
                &format!("{link_name}#{number}"),
                None,
            )
            .await;
            let opened = repo_link(&link_name, "merge", "").number(number).to_string();
            return Ok(Redirect::to(&opened).into_response());
        }
        Err(refusal) => refusal,
    };
    let values = NewMergeFormValues {
        source_repo: &form.source_repo,
        source_branch: &form.source_branch,
        target_branch: &form.target_branch,
        title: &form.title,
        description: &form.description,
        error: Some(&refusal),
    };
    let body = render_new_remote_merge(&form.peer, &repo, true, &values, &headers, locale).into_string();
    let header = render_remote_header(&form.peer, &repo, &link_name, "", "merges", &["merges"]);
    let topnav = login::topnav(&ctx, &headers).await;
    let page = layout_for_viewer(&ctx, &headers, &repo, &header, &body, &topnav, locale).await;
    Ok((StatusCode::BAD_REQUEST, Html(page)).into_response())
}

/// The number the peer gave it, or why there is none, worded for the user.
async fn ask_federation(
    federation: &FederationLink,
    new: &NewRemoteMerge<'_>,
    user_uid: &str,
    locale: Locale,
) -> Result<u64, String> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Answer {
        Opened { number: u64 },
        Refused { error: String },
    }
    let unconfirmed = |what: &str| {
        tracing::warn!(target: "webui::remote_new_merge", error = what, "no answer to a new remote merge request");
        t::create_unconfirmed(locale)
    };
    let extra = [
        (USER_UID_HEADER, user_uid.to_string()),
        (LOCALE_HEADER, locale.code().to_string()),
        ("content-type", "application/json".to_string()),
    ];
    let body = serde_json::to_vec(new).map_err(|e| unconfirmed(&e.to_string()))?;
    let url = loopback_url::from_segments(&federation.base_url, &["_remote_pulls", "create"], &[])
        .map_err(|_| unconfirmed("invalid federation address"))?;
    let answer = federation_proxy::act(federation, url, &extra, Bytes::from(body))
        .await
        .map_err(|e| unconfirmed(&format!("{:#}", anyhow::Error::new(e))))?;
    match serde_json::from_slice(&answer) {
        Ok(Answer::Opened { number }) => Ok(number),
        Ok(Answer::Refused { error }) => Err(error),
        Err(e) => Err(unconfirmed(&e.to_string())),
    }
}
