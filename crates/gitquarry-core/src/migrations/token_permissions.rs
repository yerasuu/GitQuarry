//! Migration 5: stores by permissions the API tokens that releases up to 0.8.0
//! stored by scope names, through [`ApiGrant::translated`].
//!
//! Nothing needs it to work: every request reads both forms, by that same
//! translation, so a token does the same before and after. What it ends is the
//! need to read the older one.
//!
//! Contract: 0.8.0 takes a token stored by permissions for one with none and,
//! when it notes its use, writes it back without them.
//!
//! Each token is one conditional write of a whole record, so a pass cut short
//! leaves every token in one form or the other, and the next pass goes on with
//! those left. A token used, edited or revoked meanwhile is read again: the pass
//! undoes none of it.
//!
//! [`ApiGrant::translated`]: crate::auth::entities::ApiGrant::translated

use super::{Mode, Outcome};
use crate::auth::access;
use crate::auth::entities::{ApiGrant, PersonalAccessToken};
use crate::crypto::Cipher;
use crate::storage::{Backend, Cas, cas_retry_backoff};
use anyhow::Result;
use gitquarry_wire::without_contents;
use s3db::Entity;
use std::sync::Arc;
use tracing::warn;

const MAX_ATTEMPTS: u32 = 5;

pub async fn run(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, mode: Mode) -> Result<Outcome> {
    let names = PersonalAccessToken::COLLECTION.list_names(backend.as_ref()).await?;
    let (tokens, unreadable) = super::read_every(names, |uid| async move {
        PersonalAccessToken::get(backend.as_ref(), cipher, &uid).await
    })
    .await;
    let mut older = 0;
    let mut incomplete = unreadable;
    for token in tokens.iter().filter(|token| is_older(token)) {
        older += 1;
        if mode == Mode::Report {
            continue;
        }
        match rewrite(backend.as_ref(), cipher, token.uid.as_str()).await {
            Ok(true) => {}
            Ok(false) => {
                warn!(token = %token.uid, "an access token kept changing, so it is left as an older release stored it");
                incomplete += 1;
            }
            Err(e) => {
                warn!(token = %token.uid, error = %without_contents(&e), "an access token is left as an older release stored it");
                incomplete += 1;
            }
        }
    }
    if older == 0 && incomplete == 0 {
        return Ok(Outcome::clean());
    }
    Ok(Outcome {
        summary: format!("{older} API token(s) stored by permissions instead of scope names"),
        changed: older,
        incomplete,
    })
}

fn is_older(token: &PersonalAccessToken) -> bool {
    token.api.as_ref().is_some_and(ApiGrant::is_older_form)
}

/// `false` if every attempt lost its race with another write to the token.
async fn rewrite(backend: &dyn Backend, cipher: &Cipher, uid: &str) -> Result<bool> {
    for attempt in 1..=MAX_ATTEMPTS {
        let (Some(mut token), etag) = PersonalAccessToken::get(backend, cipher, uid).await? else {
            return Ok(true);
        };
        if !is_older(&token) {
            return Ok(true);
        }
        token.api = token.api.map(|grant| grant.translated().into_owned());
        access::admit_form(backend, cipher, &token).await?;
        match token.put(backend, cipher, etag.as_deref()).await? {
            Cas::Ok => return Ok(true),
            Cas::Conflict => cas_retry_backoff(attempt).await,
        }
    }
    Ok(false)
}
