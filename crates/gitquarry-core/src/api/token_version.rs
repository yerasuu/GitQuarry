//! `X-GitQuarry-Token-Version`: an opaque digest of what the token that
//! authorised a request may do, so that a client that checked it once (`gq mcp`)
//! can tell from any later answer that it was given for another one.

use crate::auth::entities::{PersonalAccessToken, User};
use axum::http::{HeaderName, HeaderValue};
use gitquarry_wire::hex;
use sha2::{Digest, Sha256};
use std::sync::{Arc, PoisonError, RwLock};

pub(super) const HEADER: HeaderName = HeaderName::from_static("x-gitquarry-token-version");

/// Where the principal of a request leaves the version of its token for
/// [`super::limits::middleware`] to report. Overwritten when the token is read
/// again: the last one a handler was given is the one that decided the answer.
#[derive(Debug, Clone, Default)]
pub(super) struct VersionSlot(Arc<RwLock<Option<HeaderValue>>>);

impl VersionSlot {
    pub(super) fn set(&self, user: &User, token: &PersonalAccessToken) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = version(user, token);
    }

    pub(super) fn get(&self) -> Option<HeaderValue> {
        self.0.read().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// `None` for a git token, or for one that can't be serialized, which leaves the
/// answer without the header and the client to ask `whoami`.
fn version(user: &User, token: &PersonalAccessToken) -> Option<HeaderValue> {
    // Exhaustive on purpose: a new field has to be judged here for whether it changes what the token may do.
    let PersonalAccessToken {
        uid,
        owner_uid: _,
        label: _,
        token_hash: _,
        scopes,
        created_at: _,
        updated_at: _,
        expires_at: _,
        renewable_until: _,
        last_used_at: _,
        api,
        namespaces,
    } = token;
    let grant = api.as_ref()?.translated();
    // The owner being an instance admin is what makes `admin:*` count.
    let held = serde_json::to_vec(&(uid, user.is_admin, grant.as_ref(), scopes, namespaces)).ok()?;
    HeaderValue::from_str(&hex::encode(&Sha256::digest(held))).ok()
}
