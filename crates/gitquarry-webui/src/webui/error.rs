//! The handler error type every fallible route returns.

use crate::auth::web::login;
use crate::webui::guards::by_what_is_stored_now;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use gitquarry_core::app::AppContext;
use gitquarry_core::domain::{merge_request, release};
use gitquarry_core::storage::remote::AccessLost;
use gitquarry_wire::without_contents;
use tracing::error;

tokio::task_local! {
    /// This request's theme and density, scoped by `request_cache_middleware`
    /// for the same reason as `locale_pref::CURRENT_LOCALE`: the error page
    /// is built where no `HeaderMap` exists, and without them it would fall
    /// back to the OS theme and compact density, flipping a light-theme
    /// reader to a dark page on every error.
    pub(crate) static CURRENT_APPEARANCE: (&'static str, &'static str);
}

/// A handler error, with its matching status. Defaults to 500; anything
/// coming from validating client input is marked 400 and anything missing
/// 404, so client mistakes don't get reported as server failures.
#[derive(Debug)]
pub(crate) struct AppError {
    status: StatusCode,
    error: anyhow::Error,
    redirect: Option<Redirected>,
    /// The refusal is the repo being archived, which the error page words
    /// differently from a lack of access.
    archived: bool,
}

/// What the error page says, kept on the response so that
/// [`add_viewer_chrome`] can render it again under the viewer's own header:
/// the conversion into a response has no `HeaderMap` to find them with.
#[derive(Clone)]
struct ErrorPage {
    status: StatusCode,
    message: String,
    archived: bool,
}

/// Where a rejected mutation sends the browser instead of rendering the
/// error page at the POST URL, and the `Set-Cookie` carrying the reason
/// there. Built by [`AppError::flash_back`]; see `super::flash`.
#[derive(Debug)]
struct Redirected {
    location: String,
    cookie: String,
    /// See [`AppError::keeping`].
    kept: Option<String>,
}

impl AppError {
    /// The error itself, for a check that answers with one and shows it to nobody.
    pub(crate) fn into_cause(self) -> anyhow::Error {
        self.error
    }

    /// What was taken away, if that is why a write was refused, so that one a
    /// repo was archived under answers as one to a repo already archived,
    /// whichever check of the domain caught it.
    pub(crate) fn lost_access(error: &anyhow::Error) -> Option<AccessLost> {
        let archived = release::Rejection::of(error).is_some_and(|r| r.kind() == release::RejectionKind::Archived)
            || merge_request::Rejection::of(error).is_some_and(|r| r.kind() == merge_request::RejectionKind::Archived);
        AccessLost::of(error).or(archived.then_some(AccessLost::Archived))
    }

    /// Answer to a write its [`gitquarry_core::storage::remote::WriteGuard`]
    /// refused, however the handler meant to show an error of that call: the
    /// request itself was a good one, and there may be no page to go back to.
    fn access_lost(lost: AccessLost) -> Self {
        let locale = super::locale_pref::CURRENT_LOCALE
            .try_with(|locale| *locale)
            .unwrap_or(gitquarry_i18n::Locale::DEFAULT);
        use gitquarry_i18n::shared::repo as msg;
        match lost {
            AccessLost::Repo => AppError::not_found(anyhow::anyhow!("{}", msg::write_lost_repo(locale))),
            AccessLost::Credential => AppError::forbidden(anyhow::anyhow!("{}", msg::write_lost_session(locale))),
            AccessLost::Archived => AppError::archived(locale),
            AccessLost::Permission | AccessLost::Unchecked => {
                AppError::forbidden(anyhow::anyhow!("{}", msg::write_lost_permission(locale)))
            }
        }
    }

    /// A 403 for a change to an archived repo. Only for a viewer who may see
    /// the repo, since both the message and the page say it is there.
    pub(crate) fn archived(locale: gitquarry_i18n::Locale) -> Self {
        let message = gitquarry_i18n::shared::repo::repo_is_archived(locale);
        AppError {
            archived: true,
            ..AppError::forbidden(anyhow::anyhow!("{message}"))
        }
    }

    /// For the log only: it may name bucket keys and paths.
    pub(crate) fn cause(&self) -> &anyhow::Error {
        &self.error
    }

    pub(crate) fn is_bad_request(&self) -> bool {
        self.status == StatusCode::BAD_REQUEST
    }

    pub(crate) fn is_not_found(&self) -> bool {
        self.status == StatusCode::NOT_FOUND
    }

    pub(crate) fn bad_request(error: anyhow::Error) -> Self {
        if let Some(lost) = AppError::lost_access(&error) {
            return AppError::access_lost(lost);
        }
        AppError {
            status: StatusCode::BAD_REQUEST,
            error,
            redirect: None,
            archived: false,
        }
    }

    /// A 400 that goes back to the page the submit came from, carrying its
    /// reason as a flash, instead of rendering the error page at the POST
    /// target. That target answers POST only, so the error page it would
    /// otherwise render leaves the browser on a URL it can't reload — the
    /// whole point of redirecting is to end on a real GET URL.
    ///
    /// `to` has to be a page the reader can actually get back to; a
    /// handler with nowhere sensible to send them keeps
    /// [`AppError::bad_request`].
    pub(crate) fn flash_back(headers: &axum::http::HeaderMap, to: &str, error: anyhow::Error) -> Self {
        if let Some(lost) = AppError::lost_access(&error) {
            return AppError::access_lost(lost);
        }
        let cookie = super::flash::error_cookie(headers, &without_contents(&error));
        AppError {
            status: StatusCode::BAD_REQUEST,
            error,
            redirect: Some(Redirected {
                location: to.to_string(),
                cookie,
                kept: None,
            }),
            archived: false,
        }
    }

    /// A refusal of what the form held, a 400 or a 404, as one that goes back
    /// to `to` ([`Self::flash_back`]); any other is left as it is. Only for a
    /// 404 about a value typed in, never about the page `to` or its repo.
    pub(crate) fn sent_back(self, headers: &axum::http::HeaderMap, to: &str) -> Self {
        match self.status {
            StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND if self.redirect.is_none() => {
                AppError::flash_back(headers, to, self.error)
            }
            _ => self,
        }
    }

    /// Has the page this goes back to show `fields` as they were typed (see
    /// `flash::kept`). Nothing for an answer that goes nowhere.
    pub(crate) fn keeping(mut self, headers: &axum::http::HeaderMap, fields: &[(&str, &str)]) -> Self {
        if let Some(redirect) = &mut self.redirect {
            redirect.kept = Some(super::flash::kept_cookie(headers, fields));
        }
        self
    }

    pub(crate) fn not_found(error: anyhow::Error) -> Self {
        AppError {
            status: StatusCode::NOT_FOUND,
            error,
            redirect: None,
            archived: false,
        }
    }

    pub(crate) fn too_many_requests(error: anyhow::Error) -> Self {
        AppError {
            status: StatusCode::TOO_MANY_REQUESTS,
            error,
            redirect: None,
            archived: false,
        }
    }

    /// A 429 for a caller over one of the [`GitRateLimiter`] counts, whose
    /// window is a minute.
    ///
    /// [`GitRateLimiter`]: gitquarry_core::app::GitRateLimiter
    pub(crate) fn over_rate_limit(locale: gitquarry_i18n::Locale) -> Response {
        let refusal = AppError::too_many_requests(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::web::chrome::too_many_requests(locale)
        ));
        ([(header::RETRY_AFTER, "60")], refusal).into_response()
    }

    pub(crate) fn forbidden(error: anyhow::Error) -> Self {
        AppError {
            status: StatusCode::FORBIDDEN,
            error,
            redirect: None,
            archived: false,
        }
    }

    /// The request can't be served right now: a module it needs isn't
    /// configured, or the server is too busy. Unlike a 500, the message
    /// reaches the client, so it must not carry internals.
    pub(crate) fn service_unavailable(error: anyhow::Error) -> Self {
        AppError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            error,
            redirect: None,
            archived: false,
        }
    }

    /// For the `webui::raw` routes (plain/patch/rawdiff/snapshot/atom/
    /// release_asset): those promise a non-HTML body on success, so an
    /// error must stay plain text too instead of falling back to the
    /// normal HTML error page — otherwise a client parsing raw bytes gets
    /// blindsided by markup on the one path where it can't happen.
    pub(crate) fn into_plain_response(self) -> Response {
        if self.status.is_server_error() {
            error!(error = %without_contents(&self.error), "UI web request failed");
        }
        let msg = self.client_message(gitquarry_i18n::Locale::DEFAULT);
        (self.status, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], msg).into_response()
    }
}

impl AppError {
    /// Whether an `E` is in the chain of the error, as `anyhow::Error::is` tells.
    pub(crate) fn is<E: std::fmt::Display + std::fmt::Debug + Send + Sync + 'static>(&self) -> bool {
        self.error.is::<E>()
    }

    /// What the client is actually told, as opposed to what gets logged.
    ///
    /// A 4xx/503 message was written by this codebase for the person
    /// reading it — a bad rev, a failed validation, a permission refusal,
    /// "federation isn't configured" — and goes out verbatim; that's the
    /// whole point of marking those statuses explicitly.
    ///
    /// Any other 5xx is the opposite: the blanket `From<E> for AppError`
    /// below means *any* stray error becomes a 500, so the chain is whatever
    /// happened to bubble up — git's stderr (which quotes `GIT_DIR` paths),
    /// an S3 key, a bucket name, a backend endpoint URL. The full chain
    /// still reaches the operator through the `error!` log next to every
    /// call of this; the client gets a fixed sentence. A 503 is
    /// only ever built by [`Self::service_unavailable`], never by that conversion.
    fn client_message(&self, locale: gitquarry_i18n::Locale) -> String {
        if self.hides_cause() {
            gitquarry_i18n::shared::internal_error(locale)
        } else {
            format!("error: {}", without_contents(&self.error))
        }
    }

    /// [`Self::client_message`] as a clause of a sentence of the caller's own:
    /// the same text, held to the same rule, without the leading label.
    pub(crate) fn client_reason(&self, locale: gitquarry_i18n::Locale) -> String {
        if self.hides_cause() {
            gitquarry_i18n::shared::internal_error(locale)
        } else {
            without_contents(&self.error).to_string()
        }
    }

    fn hides_cause(&self) -> bool {
        self.status.is_server_error() && self.status != StatusCode::SERVICE_UNAVAILABLE
    }
}

impl IntoResponse for AppError {
    fn into_response(mut self) -> Response {
        if self.status.is_server_error() {
            error!(error = %without_contents(&self.error), "UI web request failed");
        }
        // `303` rather than axum's `307` default: the browser has to follow
        // this with a GET, otherwise it would repeat the POST that just
        // failed.
        if let Some(redirect) = self.redirect.take() {
            let mut response = (StatusCode::SEE_OTHER, ()).into_response();
            if let (Ok(location), Ok(cookie)) = (
                axum::http::HeaderValue::from_str(&redirect.location),
                axum::http::HeaderValue::from_str(&redirect.cookie),
            ) {
                response.headers_mut().insert(header::LOCATION, location);
                response.headers_mut().append(header::SET_COOKIE, cookie);
                if let Some(Ok(kept)) = redirect.kept.as_deref().map(axum::http::HeaderValue::from_str) {
                    response.headers_mut().append(header::SET_COOKIE, kept);
                }
                return response;
            }
        }
        // No `HeaderMap` reaches this conversion, so theme and density come
        // from `CURRENT_APPEARANCE`, scoped by the middleware, and fall back
        // to `prefers-color-scheme` and the dense default only outside it.
        // Locale works the same way:
        // `super::locale_pref::CURRENT_LOCALE` was already resolved (cookie,
        // then account default) by `webui::request_cache_middleware` before
        // this handler ever ran — `try_with` rather than `with` since a
        // background path constructing an `AppError` outside that
        // middleware's scope has nothing to read, and falls back to
        // `Locale::DEFAULT` same as before.
        let locale = super::locale_pref::CURRENT_LOCALE
            .try_with(|locale| *locale)
            .unwrap_or(gitquarry_i18n::Locale::DEFAULT);
        let page = ErrorPage {
            status: self.status,
            message: self.client_message(locale),
            archived: self.archived,
        };
        let mut response = (self.status, Html(page.render("", false, locale))).into_response();
        response.extensions_mut().insert(page);
        response
    }
}

impl ErrorPage {
    fn render(&self, topnav_auth: &str, signed_in: bool, locale: gitquarry_i18n::Locale) -> String {
        use gitquarry_i18n::web::chrome as c;
        let (title, hint) = match self.status {
            _ if self.archived => (c::error_title_archived(locale), c::error_hint_archived(locale)),
            StatusCode::NOT_FOUND => (c::error_title_not_found(locale), c::error_hint_not_found(locale)),
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                (c::error_title_bad_request(locale), c::error_hint_bad_request(locale))
            }
            StatusCode::FORBIDDEN if signed_in => (
                c::error_title_forbidden(locale),
                c::error_hint_forbidden_signed_in(locale),
            ),
            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
                (c::error_title_forbidden(locale), c::error_hint_forbidden(locale))
            }
            StatusCode::TOO_MANY_REQUESTS => (c::error_title_rate_limited(locale), c::error_hint_rate_limited(locale)),
            StatusCode::SERVICE_UNAVAILABLE => (c::error_title_unavailable(locale), c::error_hint_unavailable(locale)),
            _ => (c::error_title_problem(locale), c::error_hint_problem(locale)),
        };
        let offer_sign_in = !signed_in && matches!(self.status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED);
        // The message stays in the flash box so its wording and escaping are
        // the one every other error already gets; the heading, the hint and
        // the way out are what a bare red bar never offered.
        let page = maud::html! {
            div class="error-page" {
                p class="error-code" { (self.status.as_u16()) }
                h1 { (title) }
                p class="error-hint" { (hint) }
                (crate::webui::PreEscaped(super::flash::render_flash(Some(super::flash::Flash::Err(&self.message)), locale)))
                p class="error-actions" {
                    a class="btn" href="/" { (c::error_go_home(locale)) }
                    @if offer_sign_in {
                        " "
                        a class="btn secondary" href="/_login" { (c::error_sign_in(locale)) }
                    }
                }
            }
        }
        .into_string();
        let (theme, density) = CURRENT_APPEARANCE.try_with(|a| *a).unwrap_or(("", ""));
        super::page_chrome::layout("error", "", &page, topnav_auth, theme, density, locale)
    }
}

/// Gives an error page the header the viewer gets everywhere else. Depends on
/// nothing but who is asking, so it can't tell a repo they may not see from
/// one that isn't there.
pub(crate) async fn add_viewer_chrome(ctx: &AppContext, headers: &HeaderMap, mut response: Response) -> Response {
    let Some(page) = response.extensions_mut().remove::<ErrorPage>() else {
        return response;
    };
    let locale = super::locale_pref::CURRENT_LOCALE
        .try_with(|locale| *locale)
        .unwrap_or(gitquarry_i18n::Locale::DEFAULT);
    // Read afresh: the refusal may be that the session has just been revoked.
    let (topnav_auth, signed_in) = by_what_is_stored_now(ctx, async {
        let signed_in = login::current_user(ctx, headers).await.is_some();
        (login::topnav(ctx, headers).await, signed_in)
    })
    .await;
    response.headers_mut().remove(header::CONTENT_LENGTH);
    *response.body_mut() = Body::from(page.render(&topnav_auth, signed_in, locale));
    response
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        let error = e.into();
        if let Some(lost) = AppError::lost_access(&error) {
            return AppError::access_lost(lost);
        }
        // Here and not in each view because every one that opens a file or a
        // folder of a repo can be handed a stale link.
        if error.is::<gitquarry_core::git::browse::NoSuchPath>() {
            return AppError::not_found(error);
        }
        // Every handler reads the repo's config to decide who may see it, and
        // one that is gone can't answer that. The client isn't told which it
        // is: the error names the uid, and that a repo is there at all.
        if error.is::<gitquarry_core::storage::settings::MissingRepoConfig>() {
            tracing::warn!(error = %without_contents(&error), "refusing a repo that has no config.json");
            return AppError::not_found(anyhow::anyhow!("no such repo"));
        }
        AppError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error,
            redirect: None,
            archived: false,
        }
    }
}

pub(crate) type Page = Result<Html<String>, AppError>;
