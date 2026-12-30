//! `list`'s table, by the names of the permissions.

use anyhow::Result;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{ApiGrant, Permission, PersonalAccessToken, User};
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Reach, Within};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use std::collections::BTreeSet;

/// The names of what `grant` holds; one the catalogue doesn't have, which a
/// later release may have stored, still shows.
fn permission_names(grant: &ApiGrant) -> String {
    let held = grant.translated();
    let names = held.permissions.iter().map(|(&subject, &level)| {
        let entry = CATALOGUE.iter().find(|e| e.subject == subject && e.level == level);
        entry.map_or_else(|| format!("{subject:?}:{level:?}"), |e| e.name.to_string())
    });
    names.collect::<Vec<_>>().join(",")
}

fn tier(permission: Permission) -> String {
    format!("{permission:?}").to_lowercase()
}

/// The name of the namespace `uid` of `token`'s, one that is gone by its uid.
async fn name_of(ctx: &AppContext, token: &PersonalAccessToken, uid: &Uid) -> Result<String> {
    let backend = ctx.backend();
    let name = if *uid == token.owner_uid {
        let owner = access::resolve_user_uid(backend.as_ref(), &ctx.cipher, uid).await?;
        owner.map(|owner| owner.username)
    } else {
        let group = access::resolve_group_uid(backend.as_ref(), &ctx.cipher, uid).await?;
        group.map(|group| group.name)
    };
    Ok(name.unwrap_or_else(|| uid.to_string()))
}

async fn names_of(ctx: &AppContext, token: &PersonalAccessToken, places: &BTreeSet<Uid>) -> Result<String> {
    let mut names = Vec::with_capacity(places.len());
    for uid in places {
        names.push(name_of(ctx, token, uid).await?);
    }
    Ok(names.join(","))
}

/// `-` for nowhere, `own` or the namespaces it is kept to.
async fn within_of(ctx: &AppContext, token: &PersonalAccessToken, held: Option<&Within>) -> Result<String> {
    match held {
        None => Ok("-".to_string()),
        Some(Within::Own) => Ok("own".to_string()),
        Some(Within::Listed(places)) => names_of(ctx, token, places).await,
    }
}

/// Where `reach` creates repos: `any`, `own` or the namespaces it is kept to.
async fn creates_in(ctx: &AppContext, token: &PersonalAccessToken, reach: &Reach) -> Result<String> {
    match reach.create_in() {
        None => Ok("-".to_string()),
        Some(CreateIn::Instance) => Ok("any".to_string()),
        Some(CreateIn::Own) => Ok("own".to_string()),
        Some(CreateIn::Listed(places)) => names_of(ctx, token, places).await,
    }
}

pub(super) async fn list(ctx: &AppContext, user: &User) -> Result<()> {
    let backend = ctx.backend();
    let tokens = access::list_tokens_for_owner(backend.as_ref(), &ctx.cipher, &user.uid).await?;
    let header = "uid\tkind\tlabel\tpermissions\trepos\tcreated\texpires\tlast_used\tcreates_in\tpackages_in\t\
                  groups_in\tgroups";
    println!("{header}"); // stdout: the table is the CLI's answer
    for token in tokens {
        let mut repos = Vec::with_capacity(token.scopes.len());
        for (uid, permission) in &token.scopes {
            let name = settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher)
                .await?
                .map_or_else(|| uid.to_string(), |(config, _etag)| config.full_name);
            repos.push(format!("{name}:{}", tier(*permission)));
        }
        let mut places = Vec::with_capacity(token.namespaces.len());
        for (uid, permission) in &token.namespaces {
            places.push(format!("{}:{}", name_of(ctx, &token, uid).await?, tier(*permission)));
        }
        let or_dash = |names: Vec<String>| {
            if names.is_empty() {
                "-".to_string()
            } else {
                names.join(",")
            }
        };
        let permissions = token.api.as_ref().map(permission_names);
        let reach = token.api.as_ref().map(Reach::from).unwrap_or_default();
        let stamp = |at: &Option<String>| at.clone().unwrap_or_else(|| "never".to_string());
        // stdout, not tracing, because the table is the CLI's answer
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            token.uid,
            if permissions.is_some() { "api" } else { "git" },
            token.label,
            permissions.as_deref().unwrap_or("-"),
            or_dash(repos),
            token.created_at,
            stamp(&token.expires_at),
            stamp(&token.last_used_at),
            creates_in(ctx, &token, &reach).await?,
            within_of(ctx, &token, reach.packages_in()).await?,
            within_of(ctx, &token, reach.groups()).await?,
            or_dash(places),
        );
    }
    Ok(())
}
