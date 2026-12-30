//! The flags of each subcommand. One that means nothing to it is refused rather
//! than ignored, so a `revoke --repo` never looks like it narrowed anything.

use super::super::secret_output::Choice;
use super::usage::USAGE;
use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::ApiScope;
use gitquarry_core::auth::token_permissions::{CATALOGUE, Entry, TokenUse, USES};
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct Args {
    pub(super) user: Option<String>,
    pub(super) label: Option<String>,
    pub(super) repos: Vec<String>,
    /// `--group`: the namespaces whose repos the token reaches.
    pub(super) groups: Vec<String>,
    pub(super) added_groups: Vec<String>,
    pub(super) permissions: Vec<&'static Entry>,
    pub(super) removed: Vec<&'static Entry>,
    pub(super) scopes: BTreeSet<ApiScope>,
    pub(super) used: Option<&'static TokenUse>,
    pub(super) paths: Vec<String>,
    pub(super) create_in: Vec<String>,
    pub(super) add_created: bool,
    pub(super) packages_in: Vec<String>,
    pub(super) packages_anywhere: bool,
    pub(super) groups_in: Vec<String>,
    pub(super) groups_anywhere: bool,
    pub(super) whole_repos: Vec<String>,
    pub(super) lifetime: Option<Lifetime>,
    pub(super) uid: Option<String>,
    pub(super) confirmed: bool,
    pub(super) bucket: Option<String>,
    pub(super) destination: Choice,
}

fn parse_scope(value: &str) -> Result<ApiScope> {
    ApiScope::ALL
        .into_iter()
        .find(|scope| scope.as_str() == value)
        .with_context(|| format!("unknown scope '{value}'\n\n{USAGE}"))
}

fn parse_permission(value: &str) -> Result<&'static Entry> {
    CATALOGUE
        .iter()
        .find(|entry| entry.name == value)
        .with_context(|| format!("unknown permission '{value}'\n\n{USAGE}"))
}

/// `agent-create` is what the design of the tokens calls `agent`.
fn parse_use(value: &str) -> Result<&'static TokenUse> {
    let name = if value == "agent-create" { "agent" } else { value };
    USES.iter()
        .find(|used| used.name == name)
        .with_context(|| format!("unknown use '{value}'\n\n{USAGE}"))
}

/// The flags of `command`.
pub(super) fn parse(command: &str, rest: &[String]) -> Result<Args> {
    let mut args = Args::default();
    let create = command == "create";
    let edit = command == "edit";
    let sets = create || edit;
    let renews = command == "renew";
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--user" => args.user = Some(value()?),
            "--bucket" => args.bucket = Some(value()?),
            "--label" if sets => args.label = Some(value()?.trim().to_string()),
            "--repo" if sets => args.repos.push(value()?),
            "--group" if sets => args.groups.push(value()?),
            "--path" if sets => args.paths.push(value()?),
            "--permission" if sets => args.permissions.push(parse_permission(&value()?)?),
            "--scope" if sets => {
                args.scopes.insert(parse_scope(&value()?)?);
            }
            "--use" if create => {
                ensure!(args.used.is_none(), "--use: give one");
                args.used = Some(parse_use(&value()?)?);
            }
            "--create-in" if sets => args.create_in.push(value()?),
            "--add-created" if sets => args.add_created = true,
            "--packages-in" if sets => args.packages_in.push(value()?),
            "--packages-anywhere" if sets => args.packages_anywhere = true,
            "--groups-in" if sets => args.groups_in.push(value()?),
            "--groups-anywhere" if sets => args.groups_anywhere = true,
            "--expires-days" | "--no-expiry" if args.lifetime.is_some() => {
                bail!("--expires-days and --no-expiry: give one, once")
            }
            "--expires-days" if sets || renews => {
                let days = value()?;
                let days = days
                    .parse()
                    .with_context(|| format!("--expires-days: '{days}' is not a number of days"))?;
                args.lifetime = Some(Lifetime::Days(days));
            }
            "--no-expiry" if sets => args.lifetime = Some(Lifetime::NoExpiry),
            "--whole-repo" if edit => args.whole_repos.push(value()?),
            "--add-group" if edit => args.added_groups.push(value()?),
            "--remove-permission" if edit => args.removed.push(parse_permission(&value()?)?),
            "--yes" if edit => args.confirmed = true,
            "--out" if create => args.destination.out = Some(value()?.into()),
            "--copy" if create => args.destination.copy = true,
            "--show" if create => args.destination.show = true,
            uid if matches!(command, "edit" | "renew" | "revoke") && !uid.starts_with('-') && args.uid.is_none() => {
                args.uid = Some(uid.to_string())
            }
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    let ways = [
        !args.permissions.is_empty(),
        !args.scopes.is_empty(),
        args.used.is_some(),
        !args.removed.is_empty(),
    ];
    ensure!(
        ways.into_iter().filter(|&given| given).count() <= 1,
        "--permission, --scope, --use and --remove-permission: give only one of them"
    );
    ensure!(
        args.groups.is_empty() || args.added_groups.is_empty(),
        "--group and --add-group: give one of them"
    );
    Ok(args)
}
