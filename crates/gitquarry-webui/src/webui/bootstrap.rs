//! The first-boot gate. Until an instance has a login method configured,
//! `settings::web::require_admin` and `repo_settings::require_repo_authority`
//! have nothing to check a session against — that's the bootstrap window,
//! and it used to leave `/_settings`, `/_users`, `/_audit`, `/_new` and
//! every repo's settings tab open to anyone who could reach the port.
//!
//! Now that window needs [`TOKEN`]: a per-process secret handed to the
//! operator at startup (see [`offer_link`]), exchanged at `/_bootstrap?token=…`
//! for a short-lived sealed cookie that the two gates accept in place of an
//! admin session. Deliberately not a config value: a restart invalidates it,
//! so the file it is handed over in is worth nothing afterwards. Once the first password user
//! exists, `login_enforced` is true and none of this is consulted again.

use super::cookies::{get_cookie, set_cookie};
use super::error::AppError;
use super::startup_link::{LinkFile, LinkOutput, PRINT_VAR};
use anyhow::Context;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use gitquarry_core::app::AppContext;
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tracing::{info, warn};

pub(crate) const BOOTSTRAP_COOKIE: &str = "bootstrap-grant";

/// How long one exchange of [`TOKEN`] stays usable. Long enough to create
/// the first admin account without racing a clock, short enough that a
/// forgotten browser tab isn't a standing key to the instance.
const GRANT_TTL_SECS: i64 = 3600;

/// How often [`hold_link`] looks for the first password.
const CLOSED_CHECK_EVERY: Duration = Duration::from_secs(10);

/// This process's bootstrap secret — 192 bits of CSPRNG, hex. Generated on
/// first read rather than at startup so a fully bootstrapped instance never
/// mints one at all.
pub(crate) static TOKEN: LazyLock<String> = LazyLock::new(gitquarry_auth_crypto::random_token);

#[derive(Serialize, Deserialize)]
struct Grant {
    /// The real deadline, same reasoning as `auth::web::login`'s cookies:
    /// `Max-Age` only binds a cooperating browser.
    exp: u64,
}

/// Constant-time compare — the token is high-entropy, but the submitted
/// half is attacker-chosen and a byte-at-a-time short circuit costs nothing
/// to avoid (same call `csrf::ct_eq` makes).
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `true` if this request carries a live, correctly sealed bootstrap grant.
/// Only ever consulted while `login::login_enforced` is false — a grant is
/// no substitute for an admin session on a configured instance.
pub(crate) fn holds_grant(ctx: &AppContext, headers: &HeaderMap) -> bool {
    let Some(raw) = get_cookie(headers, BOOTSTRAP_COOKIE) else {
        return false;
    };
    let Ok(sealed) = B64.decode(raw) else { return false };
    let Ok(plain) = ctx.cipher.open(BOOTSTRAP_COOKIE, &sealed) else {
        return false;
    };
    let Ok(grant) = serde_json::from_slice::<Grant>(&plain) else {
        return false;
    };
    grant.exp >= unix_secs()
}

/// `GET /_bootstrap?token=…`: trades the startup token for the grant cookie
/// the two admin gates accept. Refuses outright once a login method exists,
/// so a token that leaked into a shell history can't reopen a bootstrapped
/// instance.
pub(crate) async fn handler_bootstrap_get(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let locale = super::effective_locale(&ctx, &headers).await;
    if crate::auth::web::login::login_enforced(&ctx).await {
        return Err(AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::settings::bootstrap_already_done(locale)
        )));
    }
    let submitted = params.get("token").map(String::as_str).unwrap_or("");
    if !ct_eq(submitted, &TOKEN) {
        return Err(AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::settings::bootstrap_token_invalid(locale)
        )));
    }

    let grant = Grant {
        exp: unix_secs().saturating_add(GRANT_TTL_SECS as u64),
    };
    let sealed = ctx.cipher.seal(
        BOOTSTRAP_COOKIE,
        &serde_json::to_vec(&grant)?,
        gitquarry_core::crypto::CompressionStrategy::None,
    )?;
    let (header, value) = set_cookie(&headers, BOOTSTRAP_COOKIE, &B64.encode(sealed), GRANT_TTL_SECS);
    let mut resp = Redirect::to("/_users").into_response();
    resp.headers_mut().insert(
        header,
        value
            .parse()
            .context(gitquarry_i18n::shared::auth::building_set_cookie(locale))?,
    );
    Ok(resp)
}

/// Offers the one-time bootstrap link when — and only when — the instance
/// still has no login method configured. Called once from
/// `gitquarry-server`'s startup, after settings/OIDC are resolved. The caller
/// keeps the returned file, which goes when dropped, until [`hold_link`] takes it.
///
/// A link that can't be stored is a warning and not an error: git, the API and
/// everything else serve without the admin pages.
///
/// Checks a counter that claims password users against their records first:
/// left too high, it would hide the only way into an instance where nobody
/// can log in.
pub async fn offer_link(ctx: &AppContext, web_bind: &str, output: LinkOutput) -> Option<LinkFile> {
    if ctx.oidc.is_none()
        && let Err(error) =
            gitquarry_core::auth::access::settle_password_login_count(ctx.backend().as_ref(), &ctx.cipher).await
    {
        warn!(
            error = without_contents(&error),
            "couldn't check the password-login counter against the users"
        );
    }
    if crate::auth::web::login::login_enforced(ctx).await {
        if let LinkOutput::File(path) = output
            && let Err(error) = LinkFile::remove_stale(&path)
        {
            warn!(error = %format_args!("{error:#}"), "couldn't delete an earlier bootstrap link");
        }
        return None;
    }
    let link = format!("http://{web_bind}/_bootstrap?token={}", *TOKEN);
    match output {
        LinkOutput::File(path) => match LinkFile::create(&path, &link) {
            Ok(file) => {
                info!(
                    "no login method configured yet — the admin pages are closed until you open the link in {} \
                     to create the first admin account; it dies with the process",
                    file.path().display()
                );
                Some(file)
            }
            Err(error) => {
                warn!(
                    error = %format_args!("{error:#}"),
                    "no login method configured yet, and the link that opens the admin pages couldn't be stored: they \
                     stay closed (with {PRINT_VAR}=1 it goes to this log instead)"
                );
                None
            }
        },
        LinkOutput::Log => {
            info!(
                "no login method configured yet — the admin pages are closed until you visit {link} to create the \
                 first admin account; it dies with the process"
            );
            None
        }
    }
}

/// Keeps `file` until somebody has a password, which closes `/_bootstrap`, or
/// until a drain starts. It asks the bucket, since a command run beside the
/// server can set that password too.
pub async fn hold_link(ctx: Arc<AppContext>, file: LinkFile) {
    let mut ticker = tokio::time::interval(CLOSED_CHECK_EVERY);
    while ctx.shutdown.next_tick(&mut ticker).await {
        // Only the counter: `login_enforced` reads every user record while it is
        // at zero, and takes a failed read for a configured login.
        let count = gitquarry_core::auth::access::password_login_count(ctx.backend().as_ref(), &ctx.cipher).await;
        if count.is_ok_and(|count| count.is_some_and(|count| count > 0)) {
            break;
        }
    }
    drop(file);
}
