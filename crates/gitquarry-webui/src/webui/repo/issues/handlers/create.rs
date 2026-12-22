use super::{resolve_target, tracker_unavailable};
use crate::auth::web::login;
use crate::webui::{
    AppError, State_, effective_density, effective_locale, effective_theme, layout, repo_link, require_csrf,
    require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use gitquarry_wire::tracker::CreateIssueRequest;

#[derive(serde::Deserialize)]
pub(crate) struct NewIssueForm {
    repo: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    /// Empty is "none"; any other id is checked by tracker against the
    /// repo's effective list.
    #[serde(default)]
    priority: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_create_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<NewIssueForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let req = CreateIssueRequest {
        priority: super::fields::submitted(&form.priority).map(str::to_string),
        kind: super::fields::submitted(&form.kind).map(str::to_string),
        title: form.title,
        body: form.body,
        actor: me.username,
    };
    let issue = match tracker_client::create_issue(tracker, &resolved.uid, &req).await {
        Ok(issue) => issue,
        Err(e) if !e.is::<tracker_client::TrackerRefusal>() => return Err(AppError::from(e)),
        Err(e) => {
            let topnav = login::topnav(&ctx, &headers).await;
            let (config, _etag) = resolved.remote.get_repo_config().await?;
            let draft = super::NewIssueDraft {
                title: &req.title,
                body: &req.body,
                priority: req.priority.as_deref(),
                kind: req.kind.as_deref(),
            };
            let body = super::render_new_issue_form(
                &name,
                &Default::default(),
                &draft,
                &config,
                Some(&e.to_string()),
                &headers,
                locale,
            )
            .into_string();
            return Ok(Html(layout(
                "new issue",
                "",
                &body,
                &topnav,
                effective_theme(&ctx, &headers).await,
                effective_density(&ctx, &headers).await,
                locale,
            ))
            .into_response());
        }
    };

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &req.actor,
        "issue.create",
        &format!("{name}#{}", issue.number),
        None,
    )
    .await;

    Ok(Redirect::to(&repo_link(&name, "issue", "").number(issue.number).to_string()).into_response())
}
