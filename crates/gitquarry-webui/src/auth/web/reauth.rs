//! Re-authentication gates shared by every self-service credential change:
//! prove the session holder is still the account holder before a change
//! that outlives the session itself. One copy rather than one per page, since
//! they must never drift: a gate that is stricter on one page than another is
//! only as strong as its weakest copy.

use super::{login, passkey};
use crate::webui::{bootstrap, field, url_encode};
use axum::http::HeaderMap;
use gitquarry_auth_crypto::totp;
use gitquarry_core::app::AppContext;
use gitquarry_core::app::Attempt;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::EditedBy;
use gitquarry_core::auth::entities::User;
use gitquarry_core::storage::Cas;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::{pat, security};
use gitquarry_wire::without_contents;
use maud::{Html, html};
use std::borrow::Cow;

/// What a confirmation cost: a 2FA code, which counts only once, or nothing.
///
/// The code stays spent unless the caller gives it back, which it does when the
/// change it was typed for is certain to have written nothing, having lost to
/// another or been refused first: the next one is up to half a minute away.
/// Never when something was written or may have been, which includes a bucket
/// that failed, as the answer to a write can be lost: the code would confirm a
/// second change.
#[derive(Default)]
#[must_use = "the code stays spent unless it is given back"]
pub(crate) struct Confirmed {
    spent: Option<SpentCode>,
    /// `None` when nobody was asked.
    by: Option<EditedBy<'static>>,
}

struct SpentCode {
    username: String,
    step: u64,
}

impl Confirmed {
    /// What they confirmed it with, for the audit trail of a token.
    pub(crate) fn by(&self) -> EditedBy<'static> {
        self.by.unwrap_or(EditedBy::Session)
    }

    /// Lets the code be used again, as far as the bucket lets it: one that can't
    /// be given back stays spent.
    pub(crate) async fn give_back(self, ctx: &AppContext) {
        let Some(SpentCode { username, step }) = self.spent else {
            return;
        };
        if let Err(e) = domain::user::return_totp_step(ctx, &username, step).await {
            tracing::warn!(target: "webui::reauth", error = %without_contents(&e), "couldn't give a 2FA code back");
        }
    }

    /// [`Self::give_back`] if the change is certain to have written nothing.
    pub(crate) async fn give_back_if(self, ctx: &AppContext, unwritten: bool) {
        if unwritten {
            self.give_back(ctx).await;
        }
    }

    /// [`Self::give_back`] if the one write of the change lost to another. An
    /// error doesn't say that it wrote nothing.
    pub(crate) async fn give_back_on_conflict<E>(self, ctx: &AppContext, written: &Result<Cas, E>) {
        self.give_back_if(ctx, matches!(written, Ok(Cas::Conflict))).await;
    }
}

/// The account password or a live code of a finished 2FA enrolment, whichever
/// the user has handy. A pending enrolment's secret proves nothing: whoever
/// started it has read it. A code is spent by this, as it is by a sign-in.
async fn require_reauth(
    ctx: &AppContext,
    me: &User,
    attempt: &str,
    locale: Locale,
) -> Result<(EditedBy<'static>, Confirmed), String> {
    if let Some(hash) = me.password_hash.as_deref()
        && !attempt.is_empty()
        && gitquarry_core::auth::password::verify_password(attempt, hash).await
    {
        return Ok((EditedBy::Password, Confirmed::default()));
    }
    let secret = me.totp_secret.as_deref().filter(|_| me.totp_enabled);
    let Some(step) = secret.and_then(|s| totp::matching_step(s, attempt)) else {
        return Err(gitquarry_i18n::shared::auth::wrong_password_or_code(locale));
    };
    match domain::user::record_totp_step(ctx, &me.username, step).await {
        Ok(true) => {
            let username = me.username.clone();
            let confirmed = Confirmed {
                spent: Some(SpentCode { username, step }),
                ..Confirmed::default()
            };
            Ok((EditedBy::SecondFactor, confirmed))
        }
        Ok(false) => Err(gitquarry_i18n::shared::auth::code_already_used(locale)),
        Err(e) => {
            tracing::error!(target: "webui::reauth", error = %without_contents(&e), "couldn't spend a 2FA code");
            Err(gitquarry_i18n::shared::internal_error(locale))
        }
    }
}

/// [`require_reauth`] plus the same per-username lockout `/_login` applies
/// ([`gitquarry_core::app::LoginAttempts`]). Without it this page is an
/// unmetered guessing oracle for a 6-digit TOTP code: whoever holds a
/// session cookie could grind one out here and use it to turn 2FA off,
/// while the login form's own limiter never sees a single attempt. The
/// same bucket, deliberately, not a second one — guesses made here and at
/// `/_login` are guesses at the same account and should add up.
async fn require_reauth_throttled(
    ctx: &AppContext,
    me: &User,
    attempt: &str,
    locale: Locale,
) -> Result<(EditedBy<'static>, Confirmed), String> {
    // No per-client limit: the caller is already an authenticated session,
    // so the account's own bucket is the one that matters.
    match ctx.login_attempts.begin(None, &me.username) {
        Attempt::After(wait) => tokio::time::sleep(wait).await,
        Attempt::Refused => return Err(gitquarry_i18n::shared::auth::too_many_failed_attempts(locale)),
    }
    let confirmed = require_reauth(ctx, me, attempt, locale).await?;
    ctx.login_attempts.succeeded(None, &me.username);
    Ok(confirmed)
}

/// [`confirm_identity`] in front of a change to what the account is known by: a
/// password, 2FA, a passkey, an SSH or GPG key, its email. Each outlives the
/// session, and most of them can then confirm the next change, so an account
/// with nothing to confirm with is refused as well rather than let through.
/// Where such an account gets its first credential is a sign-in through its
/// provider, or an administrator.
///
/// A caller whose change is then certain to have written nothing gives back what it cost
/// ([`Confirmed::give_back`]).
///
/// # Errors
///
/// The message to show, which says how to confirm if nothing was offered.
pub(crate) async fn confirm_credential_change(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    attempt: &str,
    locale: Locale,
) -> Result<Confirmed, String> {
    let means = Means::of(ctx, me).await;
    confirm_identity(ctx, headers, me, means, attempt.trim(), locale)
        .await
        .map(|(by, confirmed)| Confirmed {
            by: Some(by),
            ..confirmed
        })
        .map_err(|why| why.message(means, security::reauth_asks, locale))
}

/// [`confirm_credential_change`] in front of what gives somebody access, or
/// changes the account of somebody else: a stolen session could otherwise leave
/// itself another way in, or set the password that confirms everything else.
/// The one who confirms is whoever is signed in, never the account changed.
///
/// The holder of a bootstrap grant has no account to confirm with, and passes.
///
/// # Errors
///
/// As [`confirm_credential_change`].
pub(crate) async fn confirm_access_change(
    ctx: &AppContext,
    headers: &HeaderMap,
    attempt: &str,
    locale: Locale,
) -> Result<Confirmed, String> {
    if bootstrapping(ctx, headers).await {
        return Ok(Confirmed::default());
    }
    let Some(me) = login::current_user(ctx, headers).await else {
        return Err(gitquarry_i18n::shared::auth::account_no_longer_exists(locale));
    };
    confirm_credential_change(ctx, headers, &me, attempt, locale).await
}

/// Whether the request stands on a bootstrap grant, as the admin pages take it.
async fn bootstrapping(ctx: &AppContext, headers: &HeaderMap) -> bool {
    bootstrap::holds_grant(ctx, headers) && !login::login_enforced(ctx).await
}

/// What an account can confirm who it is with. With a `secret` the other two
/// aren't on offer.
#[derive(Clone, Copy)]
pub(super) struct Means {
    /// The password or a code of a finished 2FA enrolment.
    pub(super) secret: bool,
    pub(super) passkey: bool,
    /// Signing in again through the provider.
    pub(super) oidc: bool,
}

impl Means {
    pub(super) async fn of(ctx: &AppContext, me: &User) -> Self {
        if me.password_hash.is_some() || me.totp_enabled {
            return Means {
                secret: true,
                passkey: false,
                oidc: false,
            };
        }
        let passkey = passkey::can_confirm(ctx, me).await.unwrap_or_else(|e| {
            tracing::error!(target: "webui::reauth", error = %without_contents(&e), "couldn't read an account's passkeys");
            false
        });
        Means {
            secret: false,
            passkey,
            oidc: ctx.oidc.is_some() && me.email.is_some(),
        }
    }

    pub(super) fn any(self) -> bool {
        self.secret || self.passkey || self.oidc
    }
}

/// Why [`confirm_identity`] didn't.
pub(super) enum Unconfirmed {
    /// Nothing was offered to confirm with.
    Asks,
    /// What was offered is no good, with the message to show.
    Refused(String),
}

impl Unconfirmed {
    /// What to tell the account's owner; `asks` words it for an account that
    /// types a password or a code.
    pub(super) fn message(self, means: Means, asks: fn(Locale) -> String, locale: Locale) -> String {
        match self {
            Unconfirmed::Refused(message) => message,
            Unconfirmed::Asks if means.secret => asks(locale),
            Unconfirmed::Asks if means.any() => pat::asks_confirmation(locale),
            Unconfirmed::Asks => pat::cannot_confirm(locale),
        }
    }
}

/// The gate in front of whatever outlives the session: a credential, or an
/// access token made or given more, which may already be in other hands. An
/// account without a password or 2FA doesn't pass by having neither.
///
/// `attempt` is the form's `reauth` field: the password, a code, or the proof
/// `passkey.js` got. It is spent here, so call this last, once nothing else
/// can refuse the form. Answers what they confirmed it with, for the audit
/// trail, and what it cost, to give back if nothing is written after all
/// ([`Confirmed::give_back_if`]).
pub(super) async fn confirm_identity(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    means: Means,
    attempt: &str,
    locale: Locale,
) -> Result<(EditedBy<'static>, Confirmed), Unconfirmed> {
    if means.secret {
        // Not a wrong answer, so it doesn't count towards the lockout.
        if attempt.is_empty() {
            return Err(Unconfirmed::Asks);
        }
        return require_reauth_throttled(ctx, me, attempt, locale)
            .await
            .map_err(Unconfirmed::Refused);
    }
    if means.oidc && login::recently_signed_in_by_oidc(ctx, headers) {
        return Ok((EditedBy::Oidc, Confirmed::default()));
    }
    if !means.passkey || attempt.is_empty() {
        return Err(Unconfirmed::Asks);
    }
    if passkey::spend_proof(ctx, headers, me, attempt) {
        Ok((EditedBy::Passkey, Confirmed::default()))
    } else {
        Err(Unconfirmed::Refused(
            gitquarry_i18n::shared::auth::no_passkey_ceremony_in_progress(locale),
        ))
    }
}

/// How a page asks its viewer to confirm who they are, before
/// [`confirm_credential_change`] or [`confirm_access_change`] checks it.
pub(crate) struct Control {
    /// Unset for the holder of a bootstrap grant, who sees nothing of this.
    asks: bool,
    means: Means,
    /// Signed in through the provider just now, which is enough.
    recent: bool,
    /// The page to come back to from the provider.
    page: Cow<'static, str>,
}

impl Control {
    pub(crate) async fn of(
        ctx: &AppContext,
        headers: &HeaderMap,
        me: &User,
        page: impl Into<Cow<'static, str>>,
    ) -> Self {
        let means = Means::of(ctx, me).await;
        Control {
            asks: true,
            means,
            recent: means.oidc && login::recently_signed_in_by_oidc(ctx, headers),
            page: page.into(),
        }
    }

    /// [`Self::of`] whoever is signed in, for [`confirm_access_change`].
    pub(crate) async fn for_access_change(
        ctx: &AppContext,
        headers: &HeaderMap,
        page: impl Into<Cow<'static, str>>,
    ) -> Self {
        let page = page.into();
        match login::current_user(ctx, headers).await {
            Some(me) if !bootstrapping(ctx, headers).await => Self::of(ctx, headers, &me, page).await,
            _ => Control {
                asks: false,
                means: Means {
                    secret: false,
                    passkey: false,
                    oidc: false,
                },
                recent: false,
                page,
            },
        }
    }

    fn sign_in_again(&self, locale: Locale) -> Html {
        let url = format!("/_login_oidc?confirm=1&return_to={}", url_encode(&self.page));
        html! { a class="btn secondary" href=(url) { (pat::sign_in_again_button(locale)) } }
    }

    /// The `reauth` field of a form, or what takes its place. `id` must be
    /// unique on the page.
    pub(crate) fn field(&self, id: &str, locale: Locale) -> Html {
        if !self.asks {
            return html! {};
        }
        let (hint, control) = if self.means.secret {
            let input =
                html! { input type="password" name="reauth" size="30" autocomplete="current-password" id=(id); };
            (Some(security::reauth_hint(locale)), input)
        } else if self.recent {
            (None, html! { p class="muted" { (security::reauth_recent(locale)) } })
        } else {
            let control = html! {
                @if self.means.passkey { (passkey::confirm_control(&pat::confirm_with_passkey_button(locale))) }
                @if self.means.oidc { p { (self.sign_in_again(locale)) " " (security::reauth_sign_in_first(locale)) } }
                @if !self.means.any() { p { (pat::cannot_confirm(locale)) } }
            };
            (None, control)
        };
        field(
            self.means.secret.then_some(id),
            &security::reauth_label(locale),
            hint.as_deref(),
            control,
        )
    }

    /// [`Self::field`] for the form of one table row.
    pub(crate) fn inline(&self, locale: Locale) -> Html {
        if !self.asks {
            return html! {};
        }
        html! {
            @if self.means.secret {
                input type="password" name="reauth" size="16" autocomplete="current-password"
                    placeholder=(security::reauth_placeholder(locale)) aria-label=(security::reauth_label(locale));
            } @else if !self.recent {
                @if self.means.passkey { (passkey::confirm_control(&security::reauth_with_passkey_button(locale))) }
                @if self.means.oidc { (self.sign_in_again(locale)) }
            }
        }
    }
}
