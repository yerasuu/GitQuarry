//! What the instance-wide audit trail says of a token made, edited, renewed,
//! revoked or deleted once expired, whichever surface it was done through: who
//! confirmed it and all the token can do from then on, or could until revoked,
//! since the token itself may be gone, or say something else, by the time
//! somebody reads it. Never the secret nor its hash.

use super::edit::{Edited, EditedBy, grant_fields, repo_access};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::{ApiGrant, PersonalAccessToken};
use crate::auth::token_permissions::{CreateIn, Risk, Within};
use crate::storage::audit;
use crate::storage::uid::Uid;
use anyhow::Result;
use gitquarry_wire::without_contents;
use std::collections::{BTreeMap, BTreeSet};

/// The `pat.create` entry of `token`, made by `actor`. As [`audit::record`], it
/// never fails what it tells of.
pub async fn record_created(ctx: &AppContext, actor: &str, token: &PersonalAccessToken, by: EditedBy<'_>) {
    let head = format!("token={} owner={} by={by}", token.uid, token.owner_uid);
    record(ctx, actor, "pat.create", token, head).await;
}

/// The `pat.edit` entry of an edit that changed something
/// ([`Edited::is_change`]), as [`record_created`].
pub async fn record_edited(ctx: &AppContext, actor: &str, edited: &Edited, by: EditedBy<'_>) {
    record_change(ctx, actor, "pat.edit", edited, by).await;
}

/// The `pat.renew` entry of a renewal, as [`record_created`].
pub async fn record_renewed(ctx: &AppContext, actor: &str, renewed: &Edited, by: EditedBy<'_>) {
    record_change(ctx, actor, "pat.renew", renewed, by).await;
}

/// The `pat.revoke` entry of `token` as it was before [`super::revoke`] took it,
/// as [`record_created`]. Called after the revocation, which what can't be read
/// for the entry therefore can't stop.
pub async fn record_revoked(ctx: &AppContext, actor: &str, token: &PersonalAccessToken, by: EditedBy<'_>) {
    let head = format!("token={} owner={} by={by}", token.uid, token.owner_uid);
    record(ctx, actor, "pat.revoke", token, head).await;
}

/// The `pat.expire` entry of `token` as it was before the sweep of expired tokens
/// ([`super::sweep_expired`]) deleted it, as [`record_created`].
pub(super) async fn record_expired(ctx: &AppContext, token: &PersonalAccessToken) {
    let head = format!("token={} owner={} by=sweep", token.uid, token.owner_uid);
    record(ctx, audit::SYSTEM_ACTOR, "pat.expire", token, head).await;
}

async fn record_change(ctx: &AppContext, actor: &str, action: &str, edited: &Edited, by: EditedBy<'_>) {
    let token = &edited.after;
    // `by` goes before anything a client wrote, which may quote another one.
    let head = format!(
        "token={} owner={} widened={} by={by} {}",
        token.uid,
        token.owner_uid,
        edited.widens(),
        edited.changes().join("; ")
    );
    record(ctx, actor, action, token, head).await;
}

async fn record(ctx: &AppContext, actor: &str, action: &str, token: &PersonalAccessToken, head: String) {
    let detail = format!("{head}; grant: {}", described(token, &Places::of(ctx, token).await));
    let backend = ctx.backend();
    audit::record(
        backend.as_ref(),
        &ctx.cipher,
        actor,
        action,
        token.uid.as_str(),
        Some(detail),
    )
    .await;
}

/// All `token` can do and until when. Repos go by uid, which no rename changes,
/// and so do places, with the name each has now.
fn described(token: &PersonalAccessToken, places: &Places) -> String {
    // Exhaustive on purpose: a new field has to be judged here for whether the trail tells it.
    let PersonalAccessToken {
        uid: _,
        owner_uid: _,
        label,
        token_hash: _,
        scopes,
        created_at: _,
        updated_at: _,
        expires_at,
        renewable_until,
        last_used_at: _,
        api,
        namespaces,
    } = token;
    let risk = match api.as_ref().map_or(Risk::Normal, ApiGrant::risk) {
        Risk::Normal => "normal",
        Risk::Sensitive => "sensitive",
        Risk::Administration => "administration",
    };
    let mut parts = vec![
        format!("kind={}", if api.is_some() { "api" } else { "git" }),
        format!("label={label:?}"),
        format!("class={risk}"),
    ];
    if let Some(grant) = api {
        let fields = grant_fields(grant, |uid| places.named(uid));
        parts.extend(fields.map(|(field, held)| format!("{field}={held}")));
    }
    let repos = scopes
        .keys()
        .map(|repo| format!("{repo}:{}", repo_access(token, repo)))
        .collect::<Vec<_>>();
    parts.push(format!("repos=[{}]", repos.join(", ")));
    let namespaces = namespaces
        .iter()
        .map(|(place, ceiling)| format!("{}:{}", places.named(place), format!("{ceiling:?}").to_lowercase()))
        .collect::<Vec<_>>();
    parts.push(format!("namespaces=[{}]", namespaces.join(", ")));
    parts.push(format!("expires_at={}", expires_at.as_deref().unwrap_or("never")));
    if let Some(until) = renewable_until {
        parts.push(format!("renewable_until={until}"));
    }
    parts.join(" ")
}

/// The names of the groups and the personal namespace a token names anywhere.
struct Places(BTreeMap<Uid, String>);

impl Places {
    async fn of(ctx: &AppContext, token: &PersonalAccessToken) -> Self {
        let mut uids: BTreeSet<Uid> = token.namespaces.keys().cloned().collect();
        if let Some(grant) = token.api.as_ref().map(ApiGrant::translated) {
            if let Some(CreateIn::Listed(places)) = &grant.create_in {
                uids.extend(places.iter().cloned());
            }
            for within in [&grant.packages_in, &grant.groups] {
                if let Some(Within::Listed(places)) = within {
                    uids.extend(places.iter().cloned());
                }
            }
        }
        let mut names = BTreeMap::new();
        for uid in uids {
            match name_of(ctx, token, &uid).await {
                Ok(Some(name)) => {
                    names.insert(uid, name);
                }
                Ok(None) => {}
                // The entry is worth more than the name.
                Err(e) => tracing::warn!(
                    target: "gitquarry_core::pat",
                    error = %without_contents(&e),
                    "couldn't name a place of a token in the audit log"
                ),
            }
        }
        Places(names)
    }

    /// By its uid alone if it has no name: a group that is gone.
    fn named(&self, uid: &Uid) -> String {
        match self.0.get(uid) {
            Some(name) => format!("{uid}({name:?})"),
            None => uid.to_string(),
        }
    }
}

/// Whether or not the token's owner is still in the group, unlike
/// [`super::place_name`].
async fn name_of(ctx: &AppContext, token: &PersonalAccessToken, place: &Uid) -> Result<Option<String>> {
    let backend = ctx.backend();
    if *place == token.owner_uid {
        let owner = access::resolve_user_uid(backend.as_ref(), &ctx.cipher, place).await?;
        return Ok(owner.map(|owner| owner.username));
    }
    let group = access::resolve_group_uid(backend.as_ref(), &ctx.cipher, place).await?;
    Ok(group.map(|group| group.name))
}
