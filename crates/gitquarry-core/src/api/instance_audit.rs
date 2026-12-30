//! `GET /_api/v1/audit`: the instance-wide audit trail, the one `/_audit` shows,
//! for a token with `admin_audit:read` whose owner is an instance admin. It
//! only reads: no route changes or deletes an entry.
//!
//! An entry names users, groups, tokens and repos of the whole instance, private
//! ones included, which is why no older token reads it: none of their scopes
//! stands for this permission.

use super::audit::filters;
use super::auth::ApiPrincipal;
use super::cursor::{self, Page, PageRequest, PartialPage};
use super::error::{ApiError, ErrorCode};
use crate::app::AppContext;
use crate::auth::token_permissions::{Level, Subject};
use crate::storage::audit::{self, AuditEntry, TrailPage};
use axum::Json;
use axum::extract::State;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::sync::Arc;

#[derive(Serialize)]
struct EntryBody {
    at: String,
    actor: String,
    action: String,
    target: String,
    detail: Option<String>,
}

impl From<AuditEntry> for EntryBody {
    fn from(entry: AuditEntry) -> Self {
        EntryBody {
            at: entry.at,
            actor: without_secrets(&entry.actor),
            action: entry.action,
            target: without_secrets(&entry.target),
            detail: entry.detail.as_deref().map(without_secrets),
        }
    }
}

const HIDDEN: &str = "(hidden)";

/// How the secrets of personal access tokens and of federation's start.
const SECRET_PREFIXES: [&str; 2] = ["gqpat_", "token_"];
/// The hex digits that follow.
const SECRET_LEN: usize = 40;

/// `text` without what looks like a token's secret or a URL's credentials.
/// Nothing records one, but entries hold what people typed, a ban's reason or a
/// name, and may have been written by an older release; a token hands them to
/// whatever holds it.
fn without_secrets(text: &str) -> String {
    without_url_credentials(&without_tokens(text))
}

fn without_tokens(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut rest = text;
    let secret_in = |rest: &str| {
        let ends = SECRET_PREFIXES
            .iter()
            .filter_map(|prefix| Some(rest.find(prefix)? + prefix.len()));
        ends.min()
    };
    while let Some(start) = secret_in(rest) {
        let (before, after) = rest.split_at(start);
        shown.push_str(before);
        let digits = after.bytes().take_while(u8::is_ascii_hexdigit).count();
        let secret = if digits >= SECRET_LEN { digits } else { 0 };
        if secret > 0 {
            shown.push_str(HIDDEN);
        }
        rest = &after[secret..];
    }
    shown + rest
}

fn without_url_credentials(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme) = rest.find("://") {
        let (before, after) = rest.split_at(scheme + "://".len());
        shown.push_str(before);
        let ends = |c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#');
        let authority = &after[..after.find(ends).unwrap_or(after.len())];
        let credentials = authority.rfind('@').unwrap_or(0);
        if credentials > 0 {
            shown.push_str(HIDDEN);
        }
        rest = &after[credentials..];
    }
    shown + rest
}

/// `GET /_api/v1/audit[?since=&action=]`: one page of the trail, newest first,
/// optionally only the entries at or after `since` or of one `action`. A page
/// can hold fewer than `limit` items and still have a `next_cursor`, since
/// `action` is only known once an entry is read.
pub(super) async fn list(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    page: PageRequest,
    uri: Uri,
) -> Result<Response, ApiError> {
    if !principal.may(Subject::AdminAudit, Level::Read) {
        return Err(ApiError::new(
            ErrorCode::Forbidden,
            "reading the instance's audit log needs the `admin_audit:read` permission of an instance admin's token",
        )
        .with_hint(
            "`admin:read` doesn't include it; an instance admin reads the log on /_audit, and any token its own \
             writes with `GET /_api/v1/tokens/self/audit`",
        ));
    }
    let filters = filters(uri.query())?;
    // Bound to the token and the filters, as in its own trail.
    let scope = format!(
        "audit.list:{}:{}:{}",
        principal.token().uid,
        filters.since.unwrap_or_default(),
        filters.action.as_deref().unwrap_or_default()
    );
    let after = page.position(&ctx.cipher, &scope)?;
    let backend = ctx.backend();
    let TrailPage {
        entries,
        unreadable,
        next,
    } = audit::page(
        backend.as_ref(),
        &ctx.cipher,
        after.as_deref(),
        filters.since,
        page.limit(),
    )
    .await
    .map_err(|e| ApiError::internal(&e))?;
    let items = entries
        .into_iter()
        .filter(|entry| filters.action.as_ref().is_none_or(|action| *action == entry.action))
        .map(EntryBody::from)
        .collect();
    let next_cursor = next
        .map(|position| cursor::seal(&ctx.cipher, &scope, &position))
        .transpose()?;
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable,
    })
    .into_response())
}
