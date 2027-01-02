//! `/_notifications`: what the signed-in account was told of, and how many of it
//! are unread for the header of every page. The inbox is core's
//! ([`gitquarry_core::domain::inbox`]), which leaves out the issues its account
//! can't read any more, so nothing here tells of one.

use super::{confidential_badge, tracker_unavailable, when};
use crate::auth::web::login;
use crate::webui::{
    AppError, PreEscaped, State_, csrf_field, effective_locale, layout_for_viewer, no_store, repo_link, require_csrf,
    require_login, tracker_client,
};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{Html as Page, IntoResponse, Redirect, Response};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::User;
use gitquarry_core::domain::inbox::{self, MAX_NOTICES, Notice, ReadableNotice};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::notifications as t;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::NoticeReason;
use gitquarry_wire::without_contents;
use maud::{Html, html};
use std::time::Duration;
use tracing::warn;

const PAGE: &str = "/_notifications";

/// What the counter may add to a page when the tracker doesn't answer.
const COUNTER_WAIT: Duration = Duration::from_secs(1);

/// The header's link to the page, with how many are unread. A count that fails or
/// takes too long is left out: every page has it, and none is about it.
pub(crate) async fn nav_link(ctx: &AppContext, user: &User, locale: Locale) -> Html {
    if ctx.tracker.is_none() {
        return html! {};
    }
    no_store::mark();
    let unread = match tokio::time::timeout(COUNTER_WAIT, inbox::unread(ctx, user)).await {
        Ok(Ok(unread)) => unread,
        Ok(Err(e)) => {
            warn!(target: "gitquarry_webui::webui::repo::issues", error = %without_contents(&e), "could not count the unread notifications");
            inbox::Unread::default()
        }
        Err(_elapsed) => {
            warn!(target: "gitquarry_webui::webui::repo::issues", "counting the unread notifications took too long");
            inbox::Unread::default()
        }
    };
    let label = (unread.count > 0).then(|| t::unread_label(locale, unread.count, unread.has_more));
    html! {
        a href=(PAGE) id="nav-notifications" aria-label=[label] {
            (t::title(locale))
            @if unread.count > 0 {
                span class="badge accent" { (unread.count) @if unread.has_more { "+" } }
            }
        }
    }
}

pub(crate) async fn handler_notifications_get(State(ctx): State_, headers: HeaderMap) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, PAGE).await {
        Ok(me) => me,
        Err(resp) => return Ok(*resp),
    };
    let locale = effective_locale(&ctx, &headers).await;
    if ctx.tracker.is_none() {
        return Err(tracker_unavailable(locale));
    }
    no_store::mark();
    let notices = inbox::list(&ctx, &me).await.map_err(tracker_client::app_error)?;
    let body = render(&notices, &csrf_field(&headers), locale).into_string();
    let topnav = login::topnav(&ctx, &headers).await;
    Ok(Page(layout_for_viewer(&ctx, &headers, &t::title(locale), "", &body, &topnav, locale).await).into_response())
}

fn render(notices: &[ReadableNotice], csrf_html: &str, locale: Locale) -> Html {
    let unread: Vec<String> = notices
        .iter()
        .filter(|readable| !readable.notice.read)
        .map(|readable| field_value(&readable.notice))
        .collect();
    html! {
        h1 { (t::title(locale)) }
        p class="muted" { (t::intro(locale, MAX_NOTICES)) }
        @if notices.is_empty() {
            div class="empty-state" { div class="empty-state-title" { (t::none(locale)) } }
        } @else {
            @if !unread.is_empty() {
                form method="post" action="/_notifications/read" id="notifications-read-all" {
                    (PreEscaped(csrf_html))
                    @for value in &unread { input type="hidden" name="notice" value=(value); }
                    button type="submit" class="secondary" { (t::mark_all_button(locale)) }
                }
            }
            form method="post" action="/_notifications/read" {
                (PreEscaped(csrf_html))
                ul class="notifications" {
                    @for readable in notices { (row(readable, locale)) }
                }
            }
        }
    }
}

fn row(readable: &ReadableNotice, locale: Locale) -> Html {
    let ReadableNotice {
        notice,
        repo_name,
        title,
        confidential,
    } = readable;
    let reference = format!("{repo_name}#{}", notice.number);
    let reason = match notice.reason {
        NoticeReason::Asked => t::reason_asked(locale),
        NoticeReason::Assigned => t::reason_assigned(locale),
        NoticeReason::Answered => t::reason_answered(locale),
        NoticeReason::Mentioned => t::reason_mentioned(locale),
        NoticeReason::Commented => t::reason_commented(locale),
    };
    html! {
        li class="notification" data-unread[!notice.read] {
            div class="notification-text" {
                a href=(repo_link(repo_name, "issue", "").number(notice.number).to_string()) { (title) }
                @if !notice.read { " " span class="badge accent" { (t::unread_badge(locale)) } }
                " " (confidential_badge(*confidential, locale))
                p class="muted" { (reference) " · " (reason) " · " (when::time(&notice.at, locale)) }
            }
            @if !notice.read {
                button type="submit" class="secondary" name="notice" value=(field_value(notice))
                    aria-label=(t::mark_read(locale, &reference)) { (t::mark_read_button(locale)) }
            }
        }
    }
}

/// A notice as the page showed it, so that marking it leaves unread what happened to
/// the issue since. [`parse_field_value`] reads it back.
fn field_value(notice: &Notice) -> String {
    format!(
        "{} {} {} {}",
        notice.repo,
        notice.number,
        notice.reason.as_str(),
        notice.at
    )
}

fn parse_field_value(value: &str) -> Option<Notice> {
    let mut parts = value.split(' ');
    let notice = Notice {
        repo: Uid::from(parts.next()?.to_string()),
        number: parts.next()?.parse().ok()?,
        reason: NoticeReason::parse(parts.next()?)?,
        at: parts.next()?.to_string(),
        read: false,
    };
    parts.next().is_none().then_some(notice)
}

/// Marks as read the `notice` fields of the form. The answer is the same whether or
/// not the account holds them, or may read their issues.
pub(crate) async fn handler_notifications_read_post(
    State(ctx): State_,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, PAGE).await {
        Ok(me) => me,
        Err(resp) => return Ok(*resp),
    };
    let fields = || form_urlencoded::parse(&body);
    let csrf = fields().find(|(key, _)| key == "csrf").map(|(_, value)| value);
    require_csrf(&headers, csrf.as_deref().unwrap_or_default())?;
    let locale = effective_locale(&ctx, &headers).await;
    let seen = fields()
        .filter(|(key, _)| key == "notice")
        .take(MAX_NOTICES + 1)
        .map(|(_, value)| parse_field_value(&value))
        .collect::<Option<Vec<_>>>()
        .filter(|seen| seen.len() <= MAX_NOTICES)
        .ok_or_else(|| AppError::bad_request(anyhow::anyhow!("{}", t::bad_notice(locale))))?;
    if !seen.is_empty() {
        inbox::mark_read(&ctx, &me, &seen).await?;
    }
    Ok(Redirect::to(PAGE).into_response())
}
