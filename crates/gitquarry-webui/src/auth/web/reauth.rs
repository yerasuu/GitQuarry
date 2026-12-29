//! Re-authentication gates shared by every self-service credential change:
//! prove the session holder is still the account holder before a change
//! that outlives the session itself. Used by [`super::security`] (password,
//! 2FA, recovery codes) and [`super::keys`] (SSH and GPG keys) alike — one
//! copy rather than one per page, since they must never drift: a gate that
//! is stricter on one page than another is only as strong as its weakest
//! copy.

use super::{login, passkey};
use axum::http::HeaderMap;
use gitquarry_auth_crypto::totp;
use gitquarry_core::app::AppContext;
use gitquarry_core::app::Attempt;
use gitquarry_core::auth::entities::User;
use gitquarry_wire::without_contents;

/// Shared re-auth gate for `disable_totp`/`regenerate_recovery_codes`:
/// either the account password or a live TOTP code, whichever the user has
/// handy — checked here, not inside `domain::user`, so a stolen session
/// cookie alone can't turn 2FA off or invalidate someone's unused recovery
/// codes (the whole point of having either).
async fn require_reauth(me: &User, attempt: &str, locale: gitquarry_i18n::Locale) -> Result<(), String> {
    let password_ok = match me.password_hash.as_deref() {
        Some(hash) if !attempt.is_empty() => gitquarry_core::auth::password::verify_password(attempt, hash).await,
        _ => false,
    };
    let code_ok = me.totp_secret.as_deref().is_some_and(|s| totp::verify_code(s, attempt));
    if !password_ok && !code_ok {
        return Err(gitquarry_i18n::shared::auth::wrong_password_or_code(locale));
    }
    Ok(())
}

/// [`require_reauth`] plus the same per-username lockout `/_login` applies
/// ([`gitquarry_core::app::LoginAttempts`]). Without it this page is an
/// unmetered guessing oracle for a 6-digit TOTP code: whoever holds a
/// session cookie could grind one out here and use it to turn 2FA off,
/// while the login form's own limiter never sees a single attempt. The
/// same bucket, deliberately, not a second one — guesses made here and at
/// `/_login` are guesses at the same account and should add up.
pub(super) async fn require_reauth_throttled(
    ctx: &AppContext,
    me: &User,
    attempt: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(), String> {
    // No per-client limit: the caller is already an authenticated session,
    // so the account's own bucket is the one that matters.
    match ctx.login_attempts.begin(None, &me.username) {
        Attempt::After(wait) => tokio::time::sleep(wait).await,
        Attempt::Refused => return Err(gitquarry_i18n::shared::auth::too_many_failed_attempts(locale)),
    }
    require_reauth(me, attempt, locale).await?;
    ctx.login_attempts.succeeded(None, &me.username);
    Ok(())
}

fn can_reauth(me: &User) -> bool {
    me.password_hash.is_some() || me.totp_secret.is_some()
}

/// Same gate as [`require_reauth_throttled`], in front of the two actions that
/// establish a credential outliving the session that created it: a new
/// password (which then logs in on its own) and a new SSH key (which then
/// pushes on its own). Without this a stolen cookie converts itself into
/// permanent access before its 7-day TTL runs out — the same reasoning
/// `disable_totp` and `regenerate_recovery_codes` already apply, which
/// these two were missing.
///
/// Skipped only when there is genuinely nothing to re-prove: an account
/// with neither a password nor a TOTP secret (an OIDC-only user setting a
/// first password, or adding a first key) has no second factor to ask for,
/// and demanding one would lock them out of ever acquiring one.
///
/// Not for access tokens, where nothing is skipped: [`confirm_identity`].
pub(super) async fn require_reauth_for_credential_change(
    ctx: &AppContext,
    me: &User,
    attempt: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(), String> {
    if !can_reauth(me) {
        return Ok(());
    }
    require_reauth_throttled(ctx, me, attempt, locale).await
}

/// What an account can confirm who it is with, in front of an access token
/// made or given more. With a `secret` the other two aren't on offer.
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

/// The gate in front of an access token made or given more: a token outlives
/// the session, and one given more may already be in other hands. Unlike
/// [`require_reauth_for_credential_change`], an account without a password or
/// 2FA doesn't pass by having neither.
///
/// `attempt` is the form's `reauth` field: the password, a code, or the proof
/// `passkey.js` got. It is spent here, so call this last, once nothing else
/// can refuse the form.
pub(super) async fn confirm_identity(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    means: Means,
    attempt: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(), Unconfirmed> {
    if means.secret {
        // Not a wrong answer, so it doesn't count towards the lockout.
        if attempt.is_empty() {
            return Err(Unconfirmed::Asks);
        }
        // Anyone at the session can start an enrolment and read its secret.
        let mut me = me.clone();
        me.totp_secret = me.totp_secret.filter(|_| me.totp_enabled);
        return require_reauth_throttled(ctx, &me, attempt, locale)
            .await
            .map_err(Unconfirmed::Refused);
    }
    if means.oidc && login::recently_signed_in_by_oidc(ctx, headers) {
        return Ok(());
    }
    if !means.passkey || attempt.is_empty() {
        return Err(Unconfirmed::Asks);
    }
    if passkey::spend_proof(ctx, headers, me, attempt) {
        Ok(())
    } else {
        Err(Unconfirmed::Refused(
            gitquarry_i18n::shared::auth::no_passkey_ceremony_in_progress(locale),
        ))
    }
}
