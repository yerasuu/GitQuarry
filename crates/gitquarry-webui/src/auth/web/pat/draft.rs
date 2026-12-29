//! A refused form, kept while its owner signs in again through their provider.
//! It stays in their own browser, sealed: the server has nowhere to put it
//! that another process of the same instance, or a restart, would find.

use super::form::PatForm;
use crate::auth::web::login;
use crate::webui::{get_cookie, set_cookie};
use axum::http::{HeaderMap, HeaderName};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::User;
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::storage::uid::Uid;
use serde::{Deserialize, Serialize};

const COOKIE: &str = "pat-draft";
/// As long as the round trip through the provider may take.
const TTL_SECS: i64 = 600;
/// Browsers drop a cookie over 4096 bytes, name and attributes included, and
/// a proxy in front may allow no more than that for all the headers.
const MAX_LEN: usize = 3000;
const COMPRESS_FROM: usize = 256;

#[derive(Serialize, Deserialize)]
struct Draft<F> {
    owner: Uid,
    /// The real deadline: `Max-Age` binds only a browser that cooperates.
    exp: u64,
    form: F,
}

/// The `Set-Cookie` that keeps `form` for `me`, or `None` if it is too long for
/// one. [`PatForm`] itself leaves out what must not be kept.
///
/// # Errors
///
/// Sealing it failed.
pub(super) fn keep(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    form: &PatForm,
) -> anyhow::Result<Option<(HeaderName, String)>> {
    let draft = Draft {
        owner: me.uid.clone(),
        exp: login::deadline(TTL_SECS),
        form,
    };
    let sealed = ctx.cipher.seal(
        COOKIE,
        &serde_json::to_vec(&draft)?,
        CompressionStrategy::auto(COMPRESS_FROM),
    )?;
    let value = B64.encode(sealed);
    Ok((value.len() <= MAX_LEN).then(|| set_cookie(headers, COOKIE, &value, TTL_SECS)))
}

/// The form [`keep`] kept, if it was for `me` and not too long ago.
pub(super) fn open(ctx: &AppContext, headers: &HeaderMap, me: &User) -> Option<PatForm> {
    let sealed = B64.decode(get_cookie(headers, COOKIE)?).ok()?;
    let plain = ctx.cipher.open(COOKIE, &sealed).ok()?;
    let draft: Draft<PatForm> = serde_json::from_slice(&plain).ok()?;
    (draft.owner == me.uid && !login::expired(draft.exp)).then_some(draft.form)
}

pub(super) fn forget(headers: &HeaderMap) -> (HeaderName, String) {
    set_cookie(headers, COOKIE, "", 0)
}
