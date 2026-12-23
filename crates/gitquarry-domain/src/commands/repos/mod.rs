//! `gitquarry repos`: list repos by what their config says and run one
//! action over the selection. The selection (`domain::repo_select`) and the
//! plan/apply engine bound to a digest (`domain::repo_batch`) live in the
//! core; this side parses flags, opens the bucket and prints. Without
//! `--apply` nothing is written.

mod args;
mod purge;
mod reconcile;
mod render;
mod usage;

use super::operator;
use anyhow::{Context, Result, bail};
use args::{Args, Command, USAGE};
use gitquarry_core::app::AppContext;
use gitquarry_core::domain::repo_batch::{self, BatchError};
use gitquarry_core::{config, storage};
use purge::PurgeOutcome;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub async fn run(rest: &[String]) -> Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let args = match args::parse(rest, now)? {
        None => {
            println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
            return Ok(());
        }
        Some(args) => args,
    };
    let ctx = open(args.bucket.clone()).await?;
    match &args.command {
        Command::List => {
            let rows = gitquarry_core::domain::repo_select::select(&ctx, &args.selector).await?;
            emit(&args, render::rows_table(&rows), render::rows_json(&rows));
        }
        Command::Usage { top } => {
            let rows = gitquarry_core::domain::repo_select::select(&ctx, &args.selector).await?;
            let usage = usage::report(&ctx, &rows, *top).await?;
            emit(&args, render::usage_table(&usage), render::usage_json(&usage));
        }
        Command::Act(action) => act(&ctx, &args, action).await?,
        Command::Purge => purge_command(&ctx, &args).await?,
        Command::Reconcile => reconcile_command(&ctx, &args).await?,
    }
    Ok(())
}

/// Stdout carries the answer in the shape asked for; nothing else goes there.
fn emit(args: &Args, table: String, json: Value) {
    if args.json {
        println!("{json:#}"); // stdout, not tracing, because the document is the CLI's answer
    } else {
        print!("{table}"); // stdout, not tracing, because the table is the CLI's answer
    }
}

fn batch_error(e: BatchError) -> anyhow::Error {
    match e {
        BatchError::DigestMismatch { confirmed, current } => anyhow::anyhow!(
            "the repos changed since the plan was made (plan-digest {confirmed} given, {current} now); nothing was \
             written. Plan again and review the new digest"
        ),
        other => anyhow::anyhow!("{other}"),
    }
}

async fn act(ctx: &AppContext, args: &Args, action: &repo_batch::BatchAction) -> Result<()> {
    match (&args.plan_digest, args.apply) {
        (Some(digest), true) => {
            let report = repo_batch::apply(ctx, &args.selector, action, digest, &operator::actor())
                .await
                .map_err(batch_error)?;
            emit(args, render::report_table(&report), render::report_json(&report));
            let failed = report
                .results
                .iter()
                .filter(|r| r.outcome != repo_batch::ItemOutcome::Applied)
                .count();
            if failed > 0 {
                bail!("{failed} of {} repo(s) were not changed", report.results.len());
            }
        }
        _ => {
            let plan = repo_batch::plan(ctx, &args.selector, action)
                .await
                .map_err(batch_error)?;
            emit(args, render::plan_table(&plan), render::plan_json(&plan));
            // stderr, not tracing: the hint is part of the CLI's answer, and a
            // log filter must not hide how to apply the plan.
            eprintln!(
                "(dry-run -- run again with --apply --plan-digest {} to write)",
                plan.digest
            );
        }
    }
    Ok(())
}

async fn reconcile_command(ctx: &AppContext, args: &Args) -> Result<()> {
    let rows = gitquarry_core::domain::repo_select::select(ctx, &args.selector).await?;
    let entries = reconcile::run(ctx, rows, args.apply, &operator::actor()).await;
    emit(
        args,
        render::reconcile_table(&entries),
        render::reconcile_json(&entries, args.apply),
    );
    if !args.apply {
        let drifted = entries.iter().filter(|e| e.state == reconcile::State::Drifted).count();
        if drifted > 0 {
            // stderr, not tracing, because the hint is part of the CLI's answer.
            eprintln!("(dry-run -- {drifted} repo(s) drifted; run again with --apply to write the measured bytes)");
        }
    }
    let unresolved = entries.iter().filter(|e| e.unresolved()).count();
    if unresolved > 0 {
        bail!(
            "{unresolved} of {} repo(s) were not reconciled (conflict or failure)",
            entries.len()
        );
    }
    Ok(())
}

async fn purge_command(ctx: &AppContext, args: &Args) -> Result<()> {
    let rows = purge::candidates(ctx, &args.selector, args.grace).await?;
    let current = purge::digest(&ctx.bucket, &rows);
    let Some(confirmed) = args.plan_digest.as_deref().filter(|_| args.apply) else {
        let table = format!("{}plan-digest\t{current}\n", render::rows_table(&rows));
        let mut json = render::rows_json(&rows);
        json["plan_digest"] = json!(current);
        json["applied"] = json!(false);
        emit(args, table, json);
        // stderr, not tracing, for the same reason as the batch plan's hint.
        eprintln!(
            "(dry-run -- run again with --apply --plan-digest {current} --i-understand-purge to wipe these for good)"
        );
        return Ok(());
    };
    if confirmed != current {
        bail!(
            "the repos changed since the plan was made (plan-digest {confirmed} given, {current} now); nothing was \
             written. Plan again and review the new digest"
        );
    }
    let results = purge::purge(ctx, rows, &current, &operator::actor()).await;
    let state = |outcome: &PurgeOutcome| match outcome {
        PurgeOutcome::Purged => "purged",
        PurgeOutcome::Conflict => "conflict",
        PurgeOutcome::Failed(_) => "failed",
    };
    let table: String = std::iter::once("kind\tuid\tname\tresult\n".to_string())
        .chain(results.iter().map(|r| {
            let detail = match &r.outcome {
                PurgeOutcome::Failed(e) => format!("failed: {e}"),
                other => state(other).to_string(),
            };
            format!("result\t{}\t{}\t{detail}\n", r.row.uid, r.row.full_name)
        }))
        .collect();
    let json = json!({
        "applied": true,
        "plan_digest": current,
        "results": results.iter().map(|r| json!({
            "uid": r.row.uid.as_str(),
            "name": r.row.full_name,
            "result": state(&r.outcome),
            "error": match &r.outcome {
                PurgeOutcome::Failed(e) => Some(e),
                PurgeOutcome::Purged | PurgeOutcome::Conflict => None,
            },
        })).collect::<Vec<_>>(),
    });
    emit(args, table, json);
    let not_purged = results
        .iter()
        .filter(|r| !matches!(r.outcome, PurgeOutcome::Purged))
        .count();
    if not_purged > 0 {
        bail!(
            "{not_purged} of {} repo(s) were not purged: a conflict changed after the plan (plan again), a failure \
             may be half-wiped (plan and run the purge again)",
            results.len()
        );
    }
    Ok(())
}

/// An instance over the configured bucket with every optional module off:
/// nothing here serves, and no mirror syncs behind the command.
async fn open(bucket: Option<String>) -> Result<AppContext> {
    let config_path = config::Config::resolve_path()?;
    let conf =
        config::Config::load_from(&config_path).with_context(|| format!("couldn't read {}", config_path.display()))?;
    let bucket = match bucket {
        Some(b) => b,
        None => conf
            .default_bucket_name()
            .map(str::to_string)
            .context("--bucket NAME required (config has more than one bucket and no default_bucket)")?,
    };
    let bucket_cfg = conf.bucket(&bucket)?.clone();
    let backend = storage::build_backend(&bucket_cfg)?.backend;
    let cipher =
        gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), bucket_cfg.passphrase.expose())
            .await?;
    gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;
    Ok(AppContext {
        bucket,
        ssh_bind: String::new(),
        mirrors_root: std::env::temp_dir().join("gitquarry-repos-command"),
        config_path,
        exe_path: std::env::current_exe().context("locating the gitquarry binary")?,
        backend,
        locks: Default::default(),
        names_in_creation: Default::default(),
        copy_slots: Default::default(),
        incoming_bytes: Default::default(),
        cipher: Arc::new(cipher),
        mirror_max_age: std::time::Duration::from_secs(60),
        mirror_max_size_bytes: 0,
        mirror_large_repo_threshold_bytes: u64::MAX,
        oidc: None,
        search_rate_limiter: Default::default(),
        tracker_write_rate_limiter: Default::default(),
        login_attempts: Default::default(),
        username_lookups: Default::default(),
        git_rate_limiter: Default::default(),
        suggest_rate_limiter: Default::default(),
        api_limits: Default::default(),
        lfs_limits: Default::default(),
        federation: None,
        tracker: None,
        artifacts: None,
        allow_push_create: false,
        trust_forwarded_for: false,
        webhooks: Default::default(),
        mirror_asset_trust: Default::default(),
        events: Default::default(),
        mirror_sync: None,
        visible_repo_uids_cache: Default::default(),
        home_page_cache: Default::default(),
        shutdown: Default::default(),
        readiness: Default::default(),
    })
}
