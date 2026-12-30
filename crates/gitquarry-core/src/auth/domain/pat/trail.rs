//! What the instance-wide audit trail says of a token made, edited, renewed or
//! revoked, whichever surface it was done through: who confirmed it and all the
//! token can do from then on, or could until revoked, since the token itself may
//! be gone, or say something else, by the time somebody reads it. Never the
//! secret nor its hash.

use super::edit::{Edited, EditedBy, repo_access};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::{ApiGrant, PersonalAccessToken};
use crate::auth::token_permissions::{CreateIn, Risk, Within, permission_name};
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
        parts.extend(described_grant(grant, places));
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

/// All of `grant` but its paths, which go with their repo.
fn described_grant(grant: &ApiGrant, places: &Places) -> [String; 5] {
    let grant = grant.translated();
    let ApiGrant {
        // Empty once translated.
        scopes: _,
        permissions,
        paths: _,
        create_in,
        packages_in,
        groups,
        adds_created,
    } = grant.as_ref();
    let permissions: Vec<_> = permissions
        .iter()
        .map(|(&subject, &level)| permission_name(subject, level))
        .collect();
    let within = |within: &Option<Within>| match within {
        None => "none".to_string(),
        Some(Within::Own) => "own".to_string(),
        Some(Within::Listed(uids)) => places.listed(uids),
    };
    let create_in = match create_in {
        None => "none".to_string(),
        Some(CreateIn::Instance) => "instance".to_string(),
        Some(CreateIn::Own) => "own".to_string(),
        Some(CreateIn::Listed(uids)) => places.listed(uids),
    };
    [
        format!("permissions={}", permissions.join(",")),
        format!("create_in={create_in}"),
        format!("adds_created={adds_created}"),
        format!("packages_in={}", within(packages_in)),
        format!("groups_in={}", within(groups)),
    ]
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

    fn listed(&self, uids: &BTreeSet<Uid>) -> String {
        let named: Vec<_> = uids.iter().map(|uid| self.named(uid)).collect();
        format!("[{}]", named.join(", "))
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
