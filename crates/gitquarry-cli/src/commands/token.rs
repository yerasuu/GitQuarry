use super::Ctx;
use crate::cli::{ConfirmArgs, PageArgs, WriteArgs, outcome};
use crate::client::{Client, RepoName, append_query};
use crate::error::{Error, Result};
use crate::{output, paging};
use clap::{Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Tier {
    Reporter,
    Developer,
    Maintainer,
    Owner,
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Tier::Reporter => "reporter",
            Tier::Developer => "developer",
            Tier::Maintainer => "maintainer",
            Tier::Owner => "owner",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Your tokens (tokens:read), or a user's as an admin (admin_tokens:read); never a secret
    #[command(after_help = "\
Lists every token of yours, this one marked current: git and API tokens,
what they may do, where and until when. --user lists another user's, for an
instance admin with admin_tokens:read.

Examples:
  gq token list
  gq token list --user bob --all --json")]
    List {
        /// Another user's tokens, by username (instance admins)
        #[arg(long, value_name = "USERNAME")]
        user: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Show one token by uid: label, kind, permissions, repos, expiry, last use
    #[command(after_help = "Examples:\n  gq token view <uid> --json")]
    View {
        /// The token's uid, as `gq token list` shows it
        uid: String,
    },
    /// Name repos this token created or forked for itself (a token whose adds_created is true)
    #[command(after_help = "\
Only repos this very token created or forked can be added; any other repo
answers not found. A repo is given by the uid `gq repo create` or `gq repo
fork` printed: until it is added, the token can't look it up by name. A
namespace/name is looked up first, so it only reaches a repo the token
already names. A repo the token already names is left as it is, so
repeating the command changes nothing. All or nothing, at most 32 repos per
call; a token names at most 256.

Examples:
  gq token add-repo \"$(gq repo create scratch --json | jq -r .uid)\"
  gq token add-repo <uid> <uid> --ceiling developer --dry-run --json")]
    AddRepo {
        /// The repos, by uid (or namespace/name for one the token names)
        #[arg(required = true, value_name = "UID")]
        repos: Vec<String>,
        /// Highest permission the token gets on them, capped by yours (default: owner)
        #[arg(long, value_enum, value_name = "TIER")]
        ceiling: Option<Tier>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// What this token did: its own audit events, newest first
    #[command(after_help = "\
Only the writes this very token made (repo.create, repo.fork, pat.add_repo,
merges, releases, ...) and only on repos it may still read.

Examples:
  gq token audit
  gq token audit --since 2026-01-31T00:00:00Z --action repo.create --all --json")]
    Audit {
        /// Only events at or after this RFC 3339 time
        #[arg(long, value_name = "TIME")]
        since: Option<String>,
        /// Only events of this action, such as repo.create
        #[arg(long, value_name = "ACTION")]
        action: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Change a token of yours, this one by default, keeping its secret (tokens:write)
    #[command(after_help = "\
Changes what is given and leaves the rest. Any --repo, --namespace or
--permission takes the place of all of that kind the token has; --add-repo and
--remove-permission change one and keep the others; --path takes the place of
one repo's paths. Without a uid it changes this token, which may only take from
itself. --add-repo, --path and --repo on it need tokens:read.
This token must have every permission, repo, tier and path the other has, even to
take from it or rename it, so it never edits a git token. A new permission or
repo, a higher tier, another path or a later expiry is refused unless this token
also has all that the other ends up with and expires no sooner, and no token
renews the other past this one's expiry afterwards. No token gives itself
more, though it takes from itself with none. For the rest open
/_account/pat, or revoke the other. An expired token can't be edited.
`gq token view UID` shows what one has. An instance admin with
admin_tokens:write takes access or time from anyone's token this one covers, and leaves its label.

repo:create, groups and packages are held somewhere: --create-in, --groups and
--packages-in say where, and are needed when the token gets the permission.
--scope takes the older names, which say nothing of whose packages: --packages-in
goes with them when the token gets packages.

Examples:
  gq token edit <uid> --label ci
  gq token edit <uid> --permission contents:read --expires-days 7 --dry-run
  gq token edit <uid> --repo team/web:developer --repo team/api:reporter
  gq token edit <uid> --add-repo team/api:developer
  gq token edit <uid> --namespace <group-uid>:reporter
  gq token edit --remove-permission issues:write
  gq token edit <uid> --repo team/web:reporter --path team/web:docs")]
    Edit(Box<EditArgs>),
    /// Push a token's expiry to N days from now (default 90, or 30 for a sensitive or an administration one)
    #[command(after_help = "\
Sets the expiry, it doesn't add to it: fewer days than the token has left
shorten it. The server refuses more days than its maximum for what the token
can do, the `class` of `gq token view` (30 for administration, 90 for sensitive,
365 for normal, unless the operator set others), and never renews past the token's
creation plus that maximum, nor past the expiry an edit cut it to. The default
stops at both. Permissions, repos and paths never change. An expired token can't
renew itself: mint a new one on /_account/pat, or with `gitquarry token create`
on the server.

With a uid, another token of yours (tokens:write), and only one that
reaches no further than this one: no permission, repo, ceiling or path it lacks.
Never past this one's own expiry: more days are refused, and the default stops
there. From then on no token, itself included, renews the other past that date.

Examples:
  gq token renew
  gq token renew --days 30 --dry-run --json
  gq token renew <uid> --days 30")]
    Renew {
        /// Another token of yours, by uid (default: this token)
        uid: Option<String>,
        /// Days from now the token expires
        #[arg(long, value_name = "N")]
        days: Option<u32>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Revoke a token for good, this one by default (asks first; --yes to skip)
    #[command(after_help = "\
Every later request with the token fails as an unknown token would, this
command included. The token stays in gq's config until `gq auth logout`.
--dry-run checks the token and revokes nothing, and needs no --yes.

With a uid, another token of yours (tokens:write), or anyone's for an
instance admin (admin_tokens:write).

Examples:
  gq token revoke --dry-run
  gq token revoke --yes && gq auth logout
  gq token revoke <uid> --yes")]
    Revoke {
        /// Another token, by uid (default: this token)
        uid: Option<String>,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
}

#[derive(Debug, Args)]
pub struct EditArgs {
    /// The token's uid, as `gq token list` shows it (default: this token)
    uid: Option<String>,
    /// Its new label
    #[arg(long, value_name = "TEXT")]
    label: Option<String>,
    /// A permission it is to have, such as contents:read; repeat for each one
    #[arg(long = "permission", value_name = "RESOURCE:LEVEL", value_parser = parse_permission)]
    permissions: Vec<(String, String)>,
    /// A permission to take off it, with the whole resource; repeat for each one
    #[arg(long = "remove-permission", value_name = "RESOURCE:LEVEL", value_parser = parse_permission,
          conflicts_with_all = ["permissions", "scopes"])]
    removed: Vec<(String, String)>,
    /// Whether it may add to itself the repos it makes (`repo:create`, `fork:write`)
    #[arg(long, value_name = "BOOL", conflicts_with = "scopes")]
    adds_created: Option<bool>,
    /// Where it creates repos: `own`, or the uid of a group or of its owner; repeat for each uid
    #[arg(long, value_name = "PLACE")]
    create_in: Vec<String>,
    /// Which groups it reaches: `own`, or a group's uid; repeat for each uid
    #[arg(long, value_name = "PLACE")]
    groups: Vec<String>,
    /// Whose packages it reaches: `own`, or the uid of a group or of its owner; repeat for each uid
    #[arg(long, value_name = "PLACE")]
    packages_in: Vec<String>,
    /// The older name of what --permission gives, such as repo:read; repeat for each one
    #[arg(long = "scope", value_name = "SCOPE", conflicts_with_all = ["permissions", "create_in", "groups"])]
    scopes: Vec<String>,
    /// A repo it is to have, by uid or namespace/name, and the most it may do there; repeat for each one
    #[arg(long = "repo", value_name = "REPO:TIER", value_parser = parse_repo_tier)]
    repos: Vec<(String, Tier)>,
    /// A repo to add to those it has, or give another tier; without TIER a new one gets reporter
    #[arg(long = "add-repo", value_name = "REPO[:TIER]", value_parser = parse_added_repo,
          conflicts_with = "repos")]
    added_repos: Vec<(String, Option<Tier>)>,
    /// A group or personal namespace it is to have, by uid, and the most it may do in its repos; repeat for
    /// each one: they take the place of all it has
    #[arg(long = "namespace", value_name = "UID:TIER", value_parser = parse_repo_tier)]
    namespaces: Vec<(String, Tier)>,
    /// Take every group and personal namespace off it
    #[arg(long, conflicts_with = "namespaces")]
    no_namespaces: bool,
    /// A path it is to have in a repo, by uid or namespace/name; repeat for each one
    #[arg(long = "path", value_name = "REPO:PATH", value_parser = parse_repo_path)]
    paths: Vec<(String, String)>,
    /// Days from now the token expires, no later than this one if that is later than it would
    #[arg(long, value_name = "N")]
    expires_days: Option<u32>,
    #[command(flatten)]
    write: WriteArgs,
}

fn parse_permission(raw: &str) -> std::result::Result<(String, String), String> {
    raw.split_once(':')
        .map(|(resource, level)| (resource.to_string(), level.to_string()))
        .ok_or_else(|| format!("`{raw}` is not RESOURCE:LEVEL"))
}

fn parse_repo_tier(raw: &str) -> std::result::Result<(String, Tier), String> {
    let (repo, tier) = raw
        .rsplit_once(':')
        .ok_or_else(|| format!("`{raw}` is not REPO:TIER"))?;
    Ok((repo.to_string(), Tier::from_str(tier, false)?))
}

fn parse_added_repo(raw: &str) -> std::result::Result<(String, Option<Tier>), String> {
    match raw.rsplit_once(':') {
        Some(_) => parse_repo_tier(raw).map(|(repo, tier)| (repo, Some(tier))),
        None => Ok((raw.to_string(), None)),
    }
}

/// Split at the first `:`, which neither a uid nor a repo's name holds and a
/// path may.
fn parse_repo_path(raw: &str) -> std::result::Result<(String, String), String> {
    raw.split_once(':')
        .map(|(repo, path)| (repo.to_string(), path.to_string()))
        .ok_or_else(|| format!("`{raw}` is not REPO:PATH"))
}

/// The `repos` of an edit of the token `uid`: those of `tiers`, or else every
/// one it names now with those of `added`, since the API takes the whole list.
async fn edited_repos(
    client: &Client,
    uid: &str,
    tiers: &[(String, Tier)],
    added: &[(String, Option<Tier>)],
    paths: &[(String, String)],
) -> Result<Vec<Value>> {
    let mut ceilings = BTreeMap::new();
    for (repo, tier) in tiers {
        ceilings.insert(repo_uid(client, repo).await?, json!(tier.as_str()));
    }
    if tiers.is_empty() {
        let token = client.get(client.url(&["tokens", uid])?).await?;
        for repo in token["repos"].as_array().into_iter().flatten() {
            ceilings.insert(output::field(repo, "repo_uid"), repo["ceiling"].clone());
        }
    }
    for (repo, tier) in added {
        let repo_uid = repo_uid(client, repo).await?;
        match tier {
            Some(tier) => {
                ceilings.insert(repo_uid, json!(tier.as_str()));
            }
            None => {
                ceilings
                    .entry(repo_uid)
                    .or_insert_with(|| json!(Tier::Reporter.as_str()));
            }
        }
    }
    let mut lists = BTreeMap::<String, Vec<&str>>::new();
    for (repo, path) in paths {
        let repo_uid = repo_uid(client, repo).await?;
        if !ceilings.contains_key(&repo_uid) {
            return Err(Error::usage(format!("--path names {repo}, which the token would not")));
        }
        lists.entry(repo_uid).or_default().push(path);
    }
    let repos = ceilings.into_iter().map(|(repo_uid, ceiling)| {
        let mut repo = json!({ "repo_uid": repo_uid, "ceiling": ceiling });
        if let Some(paths) = lists.get(&repo_uid) {
            repo["paths"] = json!(paths);
        }
        repo
    });
    Ok(repos.collect())
}

/// What is left of the permissions of `token` without those of `removed`. Taking
/// `read` or `write` takes the resource, so nothing nobody asked to keep stays.
fn without_permissions(token: &Value, removed: &[(String, String)]) -> Result<BTreeMap<String, String>> {
    let held: BTreeMap<String, String> = token["permissions"]
        .as_object()
        .ok_or_else(|| Error::usage("a git token has no permissions"))?
        .iter()
        .filter_map(|(resource, level)| Some((resource.clone(), level.as_str()?.to_string())))
        .collect();
    let mut left = held.clone();
    for (resource, level) in removed {
        let has = held.get(resource);
        if !has.is_some_and(|has| has == level || (has == "write" && level == "read")) {
            return Err(Error::usage(format!("the token doesn't have {resource}:{level}")));
        }
        left.remove(resource);
    }
    Ok(left)
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::List { user, page } => {
            let url = match &user {
                Some(username) => {
                    let uid = super::user::user_uid(&client, username).await?;
                    client.url(&["users", &uid, "tokens"])?
                }
                None => client.url(&["tokens"])?,
            };
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|token| {
                        let label = if token["current"].as_bool() == Some(true) {
                            format!("{} (this token)", output::field(token, "label"))
                        } else {
                            output::field(token, "label")
                        };
                        vec![
                            output::field(token, "uid"),
                            label,
                            output::field(token, "kind"),
                            output::permissions(token),
                            output::selection(token),
                            output::field(token, "expires_at"),
                        ]
                    })
                    .collect();
                output::table(&["UID", "LABEL", "KIND", "MAY", "WHERE", "EXPIRES"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::View { uid } => {
            let body = client.get(client.url(&["tokens", &uid])?).await?;
            ctx.out.show(&body, describe);
        }
        Command::AddRepo { repos, ceiling, write } => {
            let mut uids = Vec::with_capacity(repos.len());
            for repo in &repos {
                uids.push(repo_uid(&client, repo).await?);
            }
            let mut fields = Map::new();
            fields.insert("repos".into(), json!(uids));
            if let Some(ceiling) = ceiling {
                fields.insert("ceiling".into(), json!(ceiling.as_str()));
            }
            let url = client.url(&["tokens", "self", "repos"])?;
            let body = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out.show(&body, |body| added(body, &write));
        }
        Command::Audit { since, action, page } => {
            let mut url = client.url(&["tokens", "self", "audit"])?;
            append_query(&mut url, &[("since", since.as_deref()), ("action", action.as_deref())]);
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|event| {
                        vec![
                            output::field(event, "at"),
                            output::field(event, "action"),
                            output::field(event, "repo"),
                            output::field(event, "request_id"),
                        ]
                    })
                    .collect();
                output::table(&["AT", "ACTION", "REPO", "REQUEST"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::Edit(args) => edit(&client, ctx, *args).await?,
        Command::Renew { uid, days, write } => {
            let mut fields = Map::new();
            if let Some(days) = days {
                fields.insert("days".into(), json!(days));
            }
            let url = client.url(&["tokens", uid.as_deref().unwrap_or("self"), "renew"])?;
            let body = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out.show(&body, |body| {
                let previous = match &body["previous_expires_at"] {
                    Value::Null => "never".to_string(),
                    _ => output::field(body, "previous_expires_at"),
                };
                let token_uid = output::field(body, "token_uid");
                let expires = output::field(body, "expires_at");
                outcome(
                    &write,
                    &format!("Token {token_uid} expires at {expires} (was {previous})"),
                    &format!("Would set token {token_uid} to expire at {expires} (now {previous})"),
                )
            });
        }
        Command::Revoke { uid, confirm, write } => {
            if !confirm.yes && !write.dry_run {
                let question = match &uid {
                    Some(uid) => format!("Revoke the token {uid}; nothing can use it again"),
                    None => "Revoke the token gq is using; nothing can use it again".to_string(),
                };
                output::confirm(&question)?;
            }
            let url = client.url(&["tokens", uid.as_deref().unwrap_or("self")])?;
            let body = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out.show(&body, |body| {
                // `DELETE /tokens/self` answers `token_uid`, `DELETE /tokens/{uid}` the token itself.
                let token_uid = match body.get("token_uid") {
                    Some(_) => output::field(body, "token_uid"),
                    None => output::field(body, "uid"),
                };
                let label = output::field(body, "label");
                outcome(
                    &write,
                    &format!("Revoked token {token_uid} ({label})"),
                    &format!("Would revoke token {token_uid} ({label})"),
                )
            });
        }
    }
    Ok(())
}

async fn edit(client: &Client, ctx: &Ctx, args: EditArgs) -> Result<()> {
    let EditArgs {
        uid,
        label,
        permissions,
        create_in,
        groups,
        packages_in,
        scopes,
        removed,
        adds_created,
        repos,
        added_repos,
        namespaces,
        no_namespaces,
        paths,
        expires_days,
        write,
    } = args;
    // This token's own permissions take no `tokens:read` to learn.
    let (uid, own) = match uid {
        Some(uid) => (uid, None),
        None => {
            let mut url = client.url(&["whoami"])?;
            url.query_pairs_mut().append_pair("limit", "1");
            let token = client.get(url).await?["token"].take();
            (output::field(&token, "uid"), Some(token))
        }
    };
    let mut fields = Map::new();
    if let Some(label) = label {
        fields.insert("label".into(), json!(label));
    }
    if !permissions.is_empty() {
        let given = permissions.len();
        let permissions: BTreeMap<_, _> = permissions.into_iter().collect();
        if permissions.len() != given {
            return Err(Error::usage(
                "--permission names a resource twice: give it one level, and `write` includes `read`",
            ));
        }
        fields.insert("permissions".into(), json!(permissions));
    }
    if !removed.is_empty() {
        let token = match own {
            Some(token) => token,
            None => client.get(client.url(&["tokens", &uid])?).await?,
        };
        fields.insert("permissions".into(), json!(without_permissions(&token, &removed)?));
    }
    if let Some(adds_created) = adds_created {
        fields.insert("adds_created".into(), json!(adds_created));
    }
    if !namespaces.is_empty() || no_namespaces {
        let namespaces: Vec<Value> = namespaces
            .iter()
            .map(|(uid, tier)| json!({ "uid": uid, "ceiling": tier.as_str() }))
            .collect();
        fields.insert("namespaces".into(), json!(namespaces));
    }
    for (key, given) in [
        ("create_in", create_in),
        ("groups", groups),
        ("packages_in", packages_in),
    ] {
        match given.as_slice() {
            [] => {}
            [all] if matches!(all.as_str(), "own" | "instance") => {
                fields.insert(key.into(), json!(all));
            }
            uids => {
                fields.insert(key.into(), json!({ "listed": uids }));
            }
        }
    }
    if !scopes.is_empty() {
        fields.insert("scopes".into(), json!(scopes));
    }
    if !repos.is_empty() || !added_repos.is_empty() || !paths.is_empty() {
        let repos = edited_repos(client, &uid, &repos, &added_repos, &paths).await?;
        fields.insert("repos".into(), json!(repos));
    }
    if let Some(days) = expires_days {
        fields.insert("expires_days".into(), json!(days));
    }
    if fields.is_empty() {
        return Err(Error::usage(
            "nothing to change: give --label, --permission, --repo, --namespace, --path, --expires-days or \
             another of the options of `gq token edit --help`",
        ));
    }
    let url = client.url(&["tokens", &uid])?;
    let body = client
        .write(Method::PATCH, url, Some(&Value::Object(fields)), &write)
        .await?;
    ctx.out.show(&body, |body| {
        format!(
            "{}\n\n{}",
            outcome(
                &write,
                &format!("Edited token {uid}"),
                &format!("Would leave token {uid} as:")
            ),
            describe(body)
        )
    });
    Ok(())
}

/// `raw` as the uid the API takes: as given, unless it is a
/// `namespace/name`, which is looked up.
async fn repo_uid(client: &Client, raw: &str) -> Result<String> {
    if !raw.contains('/') {
        return Ok(raw.to_string());
    }
    let name: RepoName = raw.parse().map_err(Error::usage)?;
    client.repo_uid(&name).await.map_err(|e| {
        if e.is_not_found() {
            e.with_hint(
                "a repo the token doesn't name yet is found only by its uid: pass the `uid` \
                 `gq repo create` or `gq repo fork` answered",
            )
        } else {
            e
        }
    })
}

fn added(body: &Value, write: &WriteArgs) -> String {
    let rows: Vec<Vec<String>> = body["repos"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|repo| {
            let state = match repo["added"].as_bool() {
                Some(true) if write.dry_run => "would add",
                Some(true) => "added",
                _ => "already named",
            };
            vec![
                output::field(repo, "repo"),
                output::field(repo, "ceiling"),
                state.into(),
            ]
        })
        .collect();
    let named = output::field(body, "named");
    let max = output::field(body, "max_named");
    format!(
        "{}\n\n{}",
        outcome(
            write,
            &format!("{named} of {max} repos named by the token"),
            &format!("Would leave the token naming {named} of {max} repos"),
        ),
        output::table(&["REPO", "CEILING", "STATE"], &rows)
    )
}

fn describe(token: &Value) -> String {
    let rows: Vec<Vec<String>> = token["repos"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|repo| {
            vec![
                output::field(repo, "repo_uid"),
                output::field(repo, "ceiling"),
                output::list(repo, "paths"),
            ]
        })
        .collect();
    [
        output::field(token, "label"),
        format!("Uid:        {}", output::field(token, "uid")),
        format!("Owner:      {}", output::field(token, "owner_uid")),
        format!("Kind:       {}", output::field(token, "kind")),
        format!("May:        {}", output::permissions(token)),
        format!("Class:      {}", output::field(token, "class")),
        format!("Creates in: {}", output::places(token, "create_in")),
        format!("Groups:     {}", output::places(token, "groups")),
        format!("Packages:   {}", output::places(token, "packages_in")),
        format!("Namespaces: {}", output::namespaces(token)),
        format!("Adds made:  {}", output::field(token, "adds_created")),
        format!("Expires:    {}", output::field(token, "expires_at")),
        format!("Last used:  {}", output::field(token, "last_used_at")),
        String::new(),
        output::table(&["REPO", "CEILING", "PATHS"], &rows),
    ]
    .join("\n")
}
