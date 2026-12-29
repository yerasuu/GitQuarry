//! `gitquarry webhook`: the webhooks of a repo's settings tab, through the
//! same [`gitquarry_core::domain::webhook`].

use super::args::{Args, Shape};
use super::secret_output::{self, Choice, Destination};
use super::{operator, secret_input};
use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::webhook::{self, NewWebhook, SecretChoice, WebhookChanges, WebhookError};
use gitquarry_core::storage::audit;
use gitquarry_core::validate;
use gitquarry_core::webhooks::delivery::{self, DeliveryId, DeliveryStatus, KEEP_DELIVERIES};
use gitquarry_core::webhooks::{SystemResolver, Webhook, WebhookEvent, WebhookId, WebhookSecret};
use std::collections::BTreeSet;

const USAGE: &str = "\
usage:
  gitquarry webhook list OWNER/NAME
  gitquarry webhook add OWNER/NAME --events EVENT[,EVENT...] (--url URL | --url-file FILE)
                                   (--secret-file FILE | --out FILE | --copy | --show)
  gitquarry webhook edit OWNER/NAME ID [--events EVENT[,EVENT...]] [--url URL | --url-file FILE]
                                       [--active on|off]
  gitquarry webhook rotate-secret OWNER/NAME ID
                                   (--secret-file FILE | --out FILE | --copy | --show)
  gitquarry webhook remove OWNER/NAME ID
  gitquarry webhook deliveries OWNER/NAME ID
  gitquarry webhook redeliver OWNER/NAME ID DELIVERY
Every one of them takes [--bucket NAME].

Manages the webhooks of a repo, as its settings tab does. A URL must pass the
[webhooks] section of gitquarry.toml. Give one whose path or query is itself a
credential, as chat services hand out, with --url-file: arguments can be read
in the process list. 'list' shows only the host.

'add' and 'rotate-secret' take the secret deliveries are signed with from
--secret-file, or generate it and give it out, only this once, to where --out,
--copy or --show says.

A running server takes a change within half a minute, and sends a redelivery
within a minute.

Events: push, issue, merge_request, merge_request_updated,
merge_request_comment, merge_request_review.";

fn shape(command: &str) -> Option<Shape> {
    const REPO: &str = "the repo, as OWNER/NAME";
    const ID: &str = "the webhook's id";
    const SWITCHES: &[&str] = &["--copy", "--show"];
    let (values, options): (&[_], &[_]) = match command {
        "list" => (&[REPO], &[]),
        "add" => (&[REPO], &["--events", "--url", "--url-file", "--secret-file", "--out"]),
        "edit" => (&[REPO, ID], &["--events", "--url", "--url-file", "--active"]),
        "rotate-secret" => (&[REPO, ID], &["--secret-file", "--out"]),
        "remove" | "deliveries" => (&[REPO, ID], &[]),
        "redeliver" => (&[REPO, ID, "the delivery's id"], &[]),
        _ => return None,
    };
    let switches = if matches!(command, "add" | "rotate-secret") {
        SWITCHES
    } else {
        &[]
    };
    Some(Shape {
        values,
        options,
        switches,
    })
}

pub async fn run(rest: &[String]) -> Result<()> {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        // stdout, not tracing, because --help output is the CLI's answer
        println!("{USAGE}\n\n{}", secret_output::USAGE);
        return Ok(());
    }
    let (command, rest) = rest
        .split_first()
        .with_context(|| format!("missing subcommand\n\n{USAGE}"))?;
    let shape = shape(command).with_context(|| format!("unknown subcommand: {command}\n\n{USAGE}"))?;
    let mut args = Args::parse(rest, &shape, USAGE)?;
    let destination = destination(command, &mut args).await?;
    let mut ctx = operator::instance(args.bucket()).await?;
    ctx.webhooks = operator::config(&ctx)?.webhooks().clone();
    let name = validate::sanitize_path(&args.value()?)?;
    let repo = operator::live_repo(&ctx, &name).await?;
    match command.as_str() {
        "list" => return list(&ctx, &repo).await,
        "add" => return add(&ctx, &repo, &name, &mut args, destination).await,
        _ => {}
    }
    let id: WebhookId = args
        .value()?
        .parse()
        .ok()
        .context("that is no webhook id ('gitquarry webhook list' shows them)")?;
    match command.as_str() {
        "edit" => edit(&ctx, &repo, &name, &id, &mut args).await,
        "rotate-secret" => rotate(&ctx, &repo, &name, &id, &mut args, destination).await,
        "remove" => {
            let removed = webhook::delete(&ctx, &repo.uid, &id).await;
            audit_if_kept(&ctx, "webhook.delete", &name, &removed).await;
            let removed = removed?;
            audited(&ctx, "webhook.delete", &name, removed.audit_detail()).await;
            println!("webhook {id} removed"); // stdout, not tracing, because the outcome is the CLI's answer
            Ok(())
        }
        "deliveries" => deliveries(&ctx, &repo, &id).await,
        _ => {
            let delivery: DeliveryId = args
                .value()?
                .parse()
                .ok()
                .context("that is no delivery id ('gitquarry webhook deliveries' shows them)")?;
            delivery::redeliver(&ctx, &repo.uid, &id, &delivery).await?;
            audited(&ctx, "webhook.redeliver", &name, format!("id={id} delivery={delivery}")).await;
            println!("delivery {delivery} queued again"); // stdout, not tracing, because the outcome is the CLI's answer
            Ok(())
        }
    }
}

async fn audited(ctx: &AppContext, action: &str, name: &str, detail: String) {
    let actor = operator::actor();
    audit::record(ctx.backend().as_ref(), &ctx.cipher, &actor, action, name, Some(detail)).await;
}

/// Audits a change that was made although it ended in an error.
async fn audit_if_kept<T>(ctx: &AppContext, action: &str, name: &str, outcome: &Result<T, WebhookError>) {
    if let Err(WebhookError::ArchivedCopyKept { webhook, .. }) = outcome {
        audited(ctx, action, name, webhook.audit_detail()).await;
    }
}

fn parse_events(list: &str) -> Result<BTreeSet<WebhookEvent>> {
    let names = list.split(',').map(str::trim).filter(|name| !name.is_empty());
    Ok(names.map(str::parse).collect::<Result<_, _>>()?)
}

async fn url(args: &mut Args) -> Result<Option<String>> {
    match (args.option("--url"), args.path("--url-file")) {
        (Some(_), Some(_)) => bail!("--url and --url-file: give one"),
        (None, Some(file)) => {
            let url = secret_input::read_secret(Some(file), "URL").await?;
            Ok(Some(url.trim().to_string()))
        }
        (url, None) => Ok(url),
    }
}

async fn own_secret(args: &mut Args) -> Result<Option<String>> {
    match args.path("--secret-file") {
        Some(file) => secret_input::read_secret(Some(file), "secret").await.map(Some),
        None => Ok(None),
    }
}

fn choice(own: Option<&str>) -> SecretChoice<'_> {
    own.map_or(SecretChoice::Generate, SecretChoice::Own)
}

/// Where a generated secret goes: nowhere for a command that generates none.
async fn destination(command: &str, args: &mut Args) -> Result<Option<Destination>> {
    if !matches!(command, "add" | "rotate-secret") {
        return Ok(None);
    }
    let choice = Choice::from_args(args);
    if args.switch("--secret-file") {
        ensure!(
            !choice.any(),
            "--secret-file gives the secret, so there is none for --out, --copy or --show"
        );
        return Ok(None);
    }
    choice.prepare().await.map(Some)
}

/// Says what happened on stderr, apart from any secret.
fn done(webhook: &Webhook, what: &str) {
    // stderr, not tracing: for the person at the terminal.
    eprintln!("webhook {} to {} {what}", webhook.id, webhook.host());
}

/// A generated secret is delivered before it replaces the old one, so that one
/// which can't be delivered leaves the webhook as it was.
async fn rotate(
    ctx: &AppContext,
    repo: &ResolvedRepo,
    name: &str,
    id: &WebhookId,
    args: &mut Args,
    destination: Option<Destination>,
) -> Result<()> {
    let own = own_secret(args).await?;
    let mut generated = None;
    let mut written = None;
    if let Some(destination) = destination {
        webhook::get(ctx, &repo.uid, id).await?;
        let secret = generated.insert(WebhookSecret::generate());
        written = Some(destination.write(&[secret.expose()]).await?);
    }
    let choice = choice(own.as_deref().or(generated.as_ref().map(WebhookSecret::expose)));
    let rotated = webhook::rotate_secret(ctx, &repo.uid, id, choice).await;
    audit_if_kept(ctx, "webhook.rotate_secret", name, &rotated).await;
    // ArchivedCopyKept: the new secret is in place all the same.
    let applied = matches!(rotated, Ok(_) | Err(WebhookError::ArchivedCopyKept { .. }));
    let issued = match (written, rotated) {
        (Some(_), Err(error)) if !applied => {
            return Err(anyhow::Error::new(error).context("the secret just given out was not set"));
        }
        (written, rotated) => {
            if let Some(written) = written {
                written.commit();
            }
            rotated?
        }
    };
    audited(ctx, "webhook.rotate_secret", name, issued.webhook.audit_detail()).await;
    done(&issued.webhook, "has a new secret");
    Ok(())
}

async fn add(
    ctx: &AppContext,
    repo: &ResolvedRepo,
    name: &str,
    args: &mut Args,
    destination: Option<Destination>,
) -> Result<()> {
    let events = args
        .option("--events")
        .with_context(|| format!("--events is required\n\n{USAGE}"))?;
    let url = url(args)
        .await?
        .with_context(|| format!("--url or --url-file is required\n\n{USAGE}"))?;
    let own = own_secret(args).await?;
    let new = NewWebhook {
        url: &url,
        events: parse_events(&events)?,
        secret: choice(own.as_deref()),
        created_by: &operator::actor(),
    };
    let issued = webhook::create(ctx, &repo.uid, new, &SystemResolver).await?;
    audited(ctx, "webhook.create", name, issued.webhook.audit_detail()).await;
    if let (Some(destination), Some(secret)) = (destination, &issued.generated_secret) {
        match destination.write(&[secret.expose()]).await {
            Ok(written) => written.commit(),
            Err(error) => return Err(withdraw(ctx, repo, name, &issued.webhook, error).await),
        }
    }
    done(&issued.webhook, "added");
    Ok(())
}

/// Removes a webhook whose generated secret reached nobody, and says so.
async fn withdraw(
    ctx: &AppContext,
    repo: &ResolvedRepo,
    name: &str,
    webhook: &Webhook,
    cause: anyhow::Error,
) -> anyhow::Error {
    let id = &webhook.id;
    let removed = webhook::delete(ctx, &repo.uid, id).await;
    match removed {
        Ok(_) | Err(WebhookError::ArchivedCopyKept { .. }) => {
            audited(ctx, "webhook.delete", name, webhook.audit_detail()).await;
            cause.context(format!("webhook {id} was removed, as nobody got its secret"))
        }
        Err(error) => cause.context(format!(
            "webhook {id} was added and could not be removed ({error}): remove it with 'gitquarry webhook remove'"
        )),
    }
}

async fn edit(ctx: &AppContext, repo: &ResolvedRepo, name: &str, id: &WebhookId, args: &mut Args) -> Result<()> {
    let events = args.option("--events").map(|list| parse_events(&list)).transpose()?;
    let active = args.on_off("--active")?;
    let url = url(args).await?;
    ensure!(
        events.is_some() || active.is_some() || url.is_some(),
        "nothing to change\n\n{USAGE}"
    );
    let current = webhook::get(ctx, &repo.uid, id).await?;
    let changes = WebhookChanges {
        url: url.as_deref().unwrap_or(&current.url),
        events: events.unwrap_or(current.events),
        active: active.unwrap_or(current.active),
    };
    let changed = webhook::update(ctx, &repo.uid, id, changes, &SystemResolver).await?;
    audited(ctx, "webhook.update", name, changed.audit_detail()).await;
    println!("webhook {id} saved"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

async fn list(ctx: &AppContext, repo: &ResolvedRepo) -> Result<()> {
    println!("ID\tHOST\tSTATE\tEVENTS"); // stdout, not tracing, because the list is the CLI's answer
    for hook in webhook::list(ctx, &repo.uid).await? {
        let state = match (&hook.disabled_reason, hook.active) {
            (Some(reason), _) => format!("disabled: {reason}"),
            (None, true) => "active".to_string(),
            (None, false) => "off".to_string(),
        };
        let events: Vec<_> = hook.events.iter().map(|event| event.as_str()).collect();
        // stdout, not tracing, because the list is the CLI's answer
        println!("{}\t{}\t{state}\t{}", hook.id, hook.host(), events.join(","));
    }
    Ok(())
}

fn status_name(status: DeliveryStatus) -> &'static str {
    match status {
        DeliveryStatus::Pending => "pending",
        DeliveryStatus::Succeeded => "succeeded",
        DeliveryStatus::Failed => "failed",
    }
}

async fn deliveries(ctx: &AppContext, repo: &ResolvedRepo, id: &WebhookId) -> Result<()> {
    // stdout, not tracing, because the list is the CLI's answer
    println!("ID\tCREATED\tEVENT\tSTATUS\tATTEMPTS\tHTTP\tERROR");
    for delivery in delivery::list_deliveries(ctx, &repo.uid, id, KEEP_DELIVERIES).await? {
        let code = delivery
            .last_status_code
            .map_or_else(|| "-".to_string(), |code| code.to_string());
        let error = delivery.last_error.map_or("-", |error| error.as_str());
        // stdout, not tracing, because the list is the CLI's answer
        println!(
            "{}\t{}\t{}\t{}\t{}\t{code}\t{error}",
            delivery.id,
            audit::format_unix_secs(delivery.created_at),
            delivery.event,
            status_name(delivery.status),
            delivery.attempts,
        );
    }
    Ok(())
}
