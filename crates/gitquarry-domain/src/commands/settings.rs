//! `gitquarry settings`: what `/_settings` changes, through the same
//! [`gitquarry_core::domain::server_settings`].

use super::args::{Args, Shape, cleared_if_empty, shown_on_off};
use super::{operator, secret_input};
use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::app::AppContext;
use gitquarry_core::backup::inventory::Selection;
use gitquarry_core::domain::server_settings::{Backup, ExternalMirrorHosts, MirrorsCache, Network, Oidc};
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_core::storage::{Cas, audit, settings};

const USAGE: &str = "\
usage:
  gitquarry settings show
  gitquarry settings footer --source-link URL|OWNER/NAME
  gitquarry settings network [--web-bind ADDR] [--ssh-bind ADDR] [--public-url URL]
  gitquarry settings mirrors-cache [--dir DIR] [--max-age AGE] [--max-size SIZE]
                                   [--large-repo-threshold SIZE]
  gitquarry settings external-mirrors --hosts PATTERN[,PATTERN...]
  gitquarry settings oidc [--issuer-url URL] [--client-id ID] [--redirect-base-url URL]
                          [--ask-client-secret | --client-secret-file FILE]
  gitquarry settings oidc --off
  gitquarry settings backup [--dest bucket:NAME|path:DIR|self] [--enabled on|off] [--interval AGE]
                            [--snapshot on|off] [--snapshot-blobs on|off] [--classes CLASS[,CLASS...]]
                            [--keep N] [--audit-keep-months N] [--delete-grace-days N] [--concurrency N]
Every one of them takes [--bucket NAME].

Shows or changes the settings the instance keeps in its bucket, as the
/_settings pages do. Only what is given changes; an empty value ('') clears it,
back to its default. AGE is like 12h or 7d, SIZE like 500M or 10G.

A running server reads the backup settings, and the external mirrors' hosts,
each time it needs them. The rest applies when it restarts, and gives way to
the matching command-line flag or environment variable.

--hosts replaces the list of hosts a mirror may reach besides the built-in
forges: 'git.example.com', '*.example.com', and with 'http://' in front plain
http too.

The OIDC client secret is typed on the terminal or read from stdin with
--ask-client-secret, or is the content of FILE. It is never taken as an
argument nor shown; 'show' says whether there is one.

Classes of a backup: git, lfs, releases, avatars, entities, audit, derived.
'gitquarry backup' runs one now.";

fn shape(section: &str) -> Result<Shape> {
    let (options, switches): (&[_], &[_]) = match section {
        "show" => (&[], &[]),
        "footer" => (&["--source-link"], &[]),
        "network" => (&["--web-bind", "--ssh-bind", "--public-url"], &[]),
        "mirrors-cache" => (&["--dir", "--max-age", "--max-size", "--large-repo-threshold"], &[]),
        "external-mirrors" => (&["--hosts"], &[]),
        "oidc" => (
            &[
                "--issuer-url",
                "--client-id",
                "--redirect-base-url",
                "--client-secret-file",
            ],
            &["--ask-client-secret", "--off"],
        ),
        "backup" => (
            &[
                "--dest",
                "--enabled",
                "--interval",
                "--snapshot",
                "--snapshot-blobs",
                "--classes",
                "--keep",
                "--audit-keep-months",
                "--delete-grace-days",
                "--concurrency",
            ],
            &[],
        ),
        other => bail!("unknown subcommand: {other}\n\n{USAGE}"),
    };
    Ok(Shape {
        options,
        switches,
        ..Shape::default()
    })
}

pub async fn run(rest: &[String]) -> Result<()> {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
        return Ok(());
    }
    let (section, rest) = rest
        .split_first()
        .with_context(|| format!("missing subcommand\n\n{USAGE}"))?;
    let mut args = Args::parse(rest, &shape(section)?, USAGE)?;
    let ctx = operator::instance(args.bucket()).await?;
    let (current, etag) = settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    if section == "show" {
        print!("{}", shown(&current)); // stdout, not tracing, because the settings are the CLI's answer
        return Ok(());
    }
    let changed = change(&ctx, section, &mut args, current.clone()).await?;
    let fields = changed_fields(&current, &changed)?;
    if fields.is_empty() {
        println!("nothing to change"); // stdout, not tracing, because the outcome is the CLI's answer
        return Ok(());
    }
    match settings::put_settings(ctx.backend().as_ref(), &changed, etag.as_deref(), &ctx.cipher).await? {
        Cas::Ok => {}
        Cas::Conflict => bail!("the settings changed meanwhile, nothing was saved: run it again"),
    }
    audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &operator::actor(),
        &format!("settings.{}", section.replace('-', "_")),
        &ctx.bucket,
        // Which ones, never their values: one is a secret.
        Some(fields.join(" ")),
    )
    .await;
    let when = match section.as_str() {
        "backup" | "external-mirrors" => "in force now",
        _ => "restart the server to apply",
    };
    println!("saved, {when}"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

/// `current` with what `args` ask of `section`.
async fn change(ctx: &AppContext, section: &str, args: &mut Args, current: ServerSettings) -> Result<ServerSettings> {
    Ok(match section {
        "footer" => ServerSettings {
            source_link: args
                .setting("--source-link")
                .with_context(|| format!("--source-link is required\n\n{USAGE}"))?,
            ..current
        },
        "network" => {
            let mut network = Network::of(&current);
            replace(&mut network.web_bind, args, "--web-bind");
            replace(&mut network.ssh_bind, args, "--ssh-bind");
            replace(&mut network.public_url, args, "--public-url");
            network.apply(current)?
        }
        "mirrors-cache" => {
            let mut cache = MirrorsCache::of(&current);
            replace(&mut cache.dir, args, "--dir");
            replace(&mut cache.max_age, args, "--max-age");
            replace(&mut cache.max_size, args, "--max-size");
            replace(&mut cache.large_repo_threshold, args, "--large-repo-threshold");
            cache.apply(current)?
        }
        "external-mirrors" => {
            let hosts = args
                .option("--hosts")
                .with_context(|| format!("--hosts is required\n\n{USAGE}"))?;
            ExternalMirrorHosts::parse(&hosts).apply(current)?
        }
        "oidc" => oidc(args, &current).await?.apply(current)?,
        "backup" => backup(args, &current)?.apply(current, &ctx.config_path, &ctx.bucket)?,
        other => bail!("unknown subcommand: {other}\n\n{USAGE}"),
    })
}

fn replace(field: &mut Option<String>, args: &mut Args, option: &str) {
    if let Some(value) = args.setting(option) {
        *field = value;
    }
}

async fn oidc(args: &mut Args, current: &ServerSettings) -> Result<Oidc> {
    let mut oidc = Oidc::of(current);
    replace(&mut oidc.issuer_url, args, "--issuer-url");
    replace(&mut oidc.client_id, args, "--client-id");
    replace(&mut oidc.redirect_base_url, args, "--redirect-base-url");
    let file = args.path("--client-secret-file");
    let ask = args.switch("--ask-client-secret");
    if args.switch("--off") {
        ensure!(
            file.is_none() && !ask,
            "--off clears the client secret, it doesn't take one"
        );
        return Ok(Oidc {
            issuer_url: None,
            client_id: None,
            client_secret: None,
            redirect_base_url: None,
        });
    }
    ensure!(
        file.is_none() || !ask,
        "--ask-client-secret and --client-secret-file: give one"
    );
    if ask || file.is_some() {
        oidc.client_secret = cleared_if_empty(&secret_input::read_secret(file, "client secret").await?);
    }
    Ok(oidc)
}

fn backup(args: &mut Args, current: &ServerSettings) -> Result<Backup> {
    let mut backup = Backup::of(current);
    replace(&mut backup.dest, args, "--dest");
    replace(&mut backup.interval, args, "--interval");
    for (field, option) in [
        (&mut backup.enabled, "--enabled"),
        (&mut backup.snapshot, "--snapshot"),
        (&mut backup.snapshot_blobs, "--snapshot-blobs"),
    ] {
        if let Some(on) = args.on_off(option)? {
            *field = on;
        }
    }
    if let Some(classes) = args.option("--classes") {
        backup.classes = parse_classes(&classes)?;
    }
    for (field, option) in [
        (&mut backup.keep, "--keep"),
        (&mut backup.audit_keep_months, "--audit-keep-months"),
        (&mut backup.delete_grace_days, "--delete-grace-days"),
        (&mut backup.concurrency, "--concurrency"),
    ] {
        if let Some(value) = args.setting(option) {
            *field = value
                .map(|n| n.parse().with_context(|| format!("{option}: '{n}' is not a number")))
                .transpose()?;
        }
    }
    Ok(backup)
}

/// Exactly the classes in `list`.
fn parse_classes(list: &str) -> Result<Selection> {
    let mut classes = Selection {
        git: false,
        lfs: false,
        releases: false,
        avatars: false,
        entities: false,
        audit: false,
        derived: false,
    };
    for class in list.split(',').map(str::trim).filter(|class| !class.is_empty()) {
        let on = match class {
            "git" => &mut classes.git,
            "lfs" => &mut classes.lfs,
            "releases" => &mut classes.releases,
            "avatars" => &mut classes.avatars,
            "entities" => &mut classes.entities,
            "audit" => &mut classes.audit,
            "derived" => &mut classes.derived,
            other => bail!(
                "--classes: '{other}' is no class of a backup (git, lfs, releases, avatars, entities, audit, derived)"
            ),
        };
        *on = true;
    }
    Ok(classes)
}

fn shown_classes(classes: Selection) -> String {
    [
        ("git", classes.git),
        ("lfs", classes.lfs),
        ("releases", classes.releases),
        ("avatars", classes.avatars),
        ("entities", classes.entities),
        ("audit", classes.audit),
        ("derived", classes.derived),
    ]
    .into_iter()
    .filter(|(_, on)| *on)
    .map(|(name, _)| name)
    .collect::<Vec<_>>()
    .join(",")
}

/// One `section.setting<TAB>value` per line, `-` for one at its default. Each
/// is named here, so a secret added to the settings isn't shown by accident.
fn shown(settings: &ServerSettings) -> String {
    let text = |value: Option<String>| value.unwrap_or_else(|| "-".to_string());
    let number = |value: Option<u32>| value.map_or_else(|| "-".to_string(), |n| n.to_string());
    let on_off = |value: bool| shown_on_off(value).to_string();
    let (network, cache) = (Network::of(settings), MirrorsCache::of(settings));
    let (oidc, backup) = (Oidc::of(settings), Backup::of(settings));
    let hosts = settings.mirror_extra_hosts.join(",");
    let secret = match settings.oidc_client_secret {
        Some(_) => "set, not shown",
        None => "-",
    };
    [
        ("footer.source-link", text(settings.source_link.clone())),
        ("network.web-bind", text(network.web_bind)),
        ("network.ssh-bind", text(network.ssh_bind)),
        ("network.public-url", text(network.public_url)),
        ("mirrors-cache.dir", text(cache.dir)),
        ("mirrors-cache.max-age", text(cache.max_age)),
        ("mirrors-cache.max-size", text(cache.max_size)),
        ("mirrors-cache.large-repo-threshold", text(cache.large_repo_threshold)),
        ("external-mirrors.hosts", text(cleared_if_empty(&hosts))),
        ("oidc.issuer-url", text(oidc.issuer_url)),
        ("oidc.client-id", text(oidc.client_id)),
        ("oidc.client-secret", secret.to_string()),
        ("oidc.redirect-base-url", text(oidc.redirect_base_url)),
        ("backup.dest", text(backup.dest)),
        ("backup.enabled", on_off(backup.enabled)),
        ("backup.interval", text(backup.interval)),
        ("backup.snapshot", on_off(backup.snapshot)),
        ("backup.snapshot-blobs", on_off(backup.snapshot_blobs)),
        ("backup.classes", shown_classes(backup.classes)),
        ("backup.keep", number(backup.keep)),
        ("backup.audit-keep-months", number(backup.audit_keep_months)),
        ("backup.delete-grace-days", number(backup.delete_grace_days)),
        ("backup.concurrency", number(backup.concurrency)),
    ]
    .into_iter()
    .map(|(name, value)| format!("{name}\t{value}\n"))
    .collect()
}

/// The names of the stored fields that differ.
fn changed_fields(before: &ServerSettings, after: &ServerSettings) -> Result<Vec<String>> {
    let (before, after) = (serde_json::to_value(before)?, serde_json::to_value(after)?);
    let after = after.as_object().context("the settings are not an object")?;
    Ok(after
        .iter()
        .filter(|(name, value)| before.get(name.as_str()) != Some(value))
        .map(|(name, _)| name.clone())
        .collect())
}
