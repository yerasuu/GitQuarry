//! `gitquarry user vouch` and `user unvouch`: an operator's word for since when
//! an account from before 0.9.0 has had its name, through
//! [`gitquarry_core::auth::domain::vouch`].

use super::args::{Args, Shape};
use super::operator;
use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::vouch::{self, Evidence};
use gitquarry_core::auth::entities::User;
use gitquarry_core::storage::{Cas, audit};
use gitquarry_forge_clients::stamp::to_unix;
use gitquarry_wire::time::format_unix_secs;
use gitquarry_wire::without_contents;
use sha2::{Digest, Sha256};

const DRY_RUN: &str = "(dry-run -- run again with --apply to write)";

/// `rest` is what follows `user vouch`, `usage` the text of `gitquarry user`.
pub(super) async fn vouch(rest: &[String], usage: &str) -> Result<()> {
    if rest.iter().any(|arg| arg == "--all") {
        return vouch_all(rest, usage).await;
    }
    let shape = Shape {
        values: &["the account's name, or --all"],
        options: &["--since"],
        switches: &["--apply"],
    };
    let mut args = Args::parse(rest, &shape, usage)?;
    let given = args.option("--since").map(|since| parse_since(&since)).transpose()?;
    let ctx = operator::instance(args.bucket()).await?;
    let (user, etag) = account(&ctx, &args.value()?).await?;
    let evidence = Evidence::gather(&ctx).await?;
    let (since, by) = match given {
        Some(since) => (since, "operator"),
        None => (recorded(&user, &evidence)?, "audit-trail"),
    };
    vouch::check(&user, since, &evidence)?;
    let name = user.username.clone();
    let shown = format_unix_secs(since);
    // stdout, not tracing, because the plan is the CLI's answer
    println!("name\t{name}\nuid\t{}\nvouched-since\t{shown}\nby\t{by}", user.uid);
    for repo in evidence.repos_gained(&user, since) {
        println!("gains-repo\t{repo}"); // stdout, not tracing, because the plan is the CLI's answer
    }
    for repo in evidence.others_undated_repos(&user) {
        // stderr, not tracing: for the person at the terminal
        eprintln!("note: {repo} is somebody else's, so the name has changed hands; nothing says when");
    }
    match evidence.trail_starts() {
        Some(starts) if starts <= shown.as_str() => {}
        starts => {
            let starts = starts.map_or_else(|| "now".to_string(), |starts| format!("at {starts}"));
            // stderr, as above
            eprintln!(
                "note: the audit trail starts {starts}: whether somebody else had the name before is for you to know"
            );
        }
    }
    if !args.switch("--apply") {
        eprintln!("{DRY_RUN}"); // stderr, as above
        return Ok(());
    }
    save(&ctx, user, &etag, since, by, &evidence).await?;
    eprintln!("'{name}': vouched for since {shown}"); // stderr, as above
    Ok(())
}

/// `rest` is what follows `user unvouch`, `usage` as in [`vouch`].
pub(super) async fn unvouch(rest: &[String], usage: &str) -> Result<()> {
    let shape = Shape {
        values: &["the account's name"],
        options: &[],
        switches: &["--apply"],
    };
    let mut args = Args::parse(rest, &shape, usage)?;
    let ctx = operator::instance(args.bucket()).await?;
    let (user, etag) = account(&ctx, &args.value()?).await?;
    let (name, uid) = (user.username.clone(), user.uid.clone());
    let since = user.vouched_since.clone();
    let since = since.with_context(|| format!("nobody vouched for '{name}'"))?;
    if !args.switch("--apply") {
        println!("name\t{name}\nuid\t{uid}\nvouched-since\t{since}"); // stdout, not tracing, because the plan is the CLI's answer
        eprintln!("{DRY_RUN}"); // stderr, not tracing: for the person at the terminal
        return Ok(());
    }
    unchanged_since_read(vouch::withdraw(&ctx, user, &etag).await?)?;
    record(&ctx, "user.unvouch", &name, format!("since={since} uid={uid}")).await?;
    eprintln!("'{name}': no longer vouched for"); // stderr, not tracing: for the person at the terminal
    Ok(())
}

/// An account with neither a creation date nor anybody's word.
struct Row {
    user: User,
    etag: String,
    /// `None` if only the operator can tell.
    since: Option<u64>,
}

async fn vouch_all(rest: &[String], usage: &str) -> Result<()> {
    let shape = Shape {
        values: &[],
        options: &["--plan-digest"],
        switches: &["--all", "--apply"],
    };
    let mut args = Args::parse(rest, &shape, usage)?;
    let confirmed = args.option("--plan-digest");
    ensure!(
        confirmed.is_some() == args.switch("--apply"),
        "--all needs both --apply and the --plan-digest of the list it is for, or neither\n\n{usage}"
    );
    let ctx = operator::instance(args.bucket()).await?;
    let mut undated = Vec::new();
    let backend = ctx.latest_backend();
    let mut names = access::list_usernames(backend.as_ref()).await?;
    names.sort_unstable();
    for name in names {
        let (Some(user), Some(etag)) = access::get_user(backend.as_ref(), &ctx.cipher, &name).await? else {
            continue;
        };
        if user.created_at.is_none() && user.vouched_since.is_none() {
            undated.push((user, etag));
        }
    }
    let evidence = Evidence::gather(&ctx).await?;
    let rows: Vec<_> = undated
        .into_iter()
        .map(|(user, etag)| Row {
            since: recorded(&user, &evidence).ok(),
            user,
            etag,
        })
        .collect();
    let current = digest(&ctx.bucket, &rows);
    if let Some(confirmed) = confirmed {
        ensure!(
            confirmed == current,
            "the accounts changed since the list was made (plan-digest {confirmed} given, {current} now); nothing was \
             written. List them again and review the new digest"
        );
        return apply_all(&ctx, rows, &evidence).await;
    }
    // stdout, not tracing, because the plan is the CLI's answer
    println!("NAME\tVOUCHED SINCE\tNOTE");
    for Row { user, since, .. } in &rows {
        let (shown, note) = match since {
            Some(since) => {
                let gained = evidence.repos_gained(user, *since).count();
                (format_unix_secs(*since), format!("{gained} repo(s) gained"))
            }
            None => ("-".to_string(), left_out(user, &evidence)),
        };
        println!("{}\t{shown}\t{note}", user.username); // stdout, as above
    }
    println!("plan-digest\t{current}"); // stdout, as above
    // stderr, not tracing: for the person at the terminal
    eprintln!("(dry-run -- run again with --all --apply --plan-digest {current} to write)");
    Ok(())
}

async fn apply_all(ctx: &AppContext, rows: Vec<Row>, evidence: &Evidence) -> Result<()> {
    println!("NAME\tVOUCHED SINCE\tRESULT"); // stdout, not tracing, because the result is the CLI's answer
    let mut failed = 0_usize;
    for Row { user, etag, since } in rows {
        let Some(since) = since else { continue };
        let name = user.username.clone();
        let result = match save(ctx, user, &etag, since, "audit-trail", evidence).await {
            Ok(()) => "vouched".to_string(),
            Err(e) => {
                failed += 1;
                format!("failed: {}", without_contents(&e))
            }
        };
        println!("{name}\t{}\t{result}", format_unix_secs(since)); // stdout, as above
    }
    ensure!(failed == 0, "{failed} account(s) failed: list them again");
    Ok(())
}

/// Covers the bucket, so that a list reviewed on one can't confirm another, and
/// what would be written. Not the etags, which any sign-in changes.
fn digest(bucket: &str, rows: &[Row]) -> String {
    let mut hasher = Sha256::new();
    let mut field = |text: &str| {
        hasher.update((text.len() as u64).to_le_bytes());
        hasher.update(text);
    };
    field("gitquarry.user-vouch.v1");
    field(bucket);
    for Row { user, since, .. } in rows {
        if let Some(since) = since {
            field(user.uid.as_str());
            field(&user.username);
            field(&format_unix_secs(*since));
        }
    }
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn left_out(user: &User, evidence: &Evidence) -> String {
    match evidence.earliest(user) {
        Some(earliest) => format!("needs --since, not before {}: {}", earliest.at, earliest.why),
        None => "needs --since".to_string(),
    }
}

/// When the audit trail says `user` was created.
fn recorded(user: &User, evidence: &Evidence) -> Result<u64> {
    let name = &user.username;
    if let Some(at) = evidence.creation(user) {
        return seconds(at).with_context(|| format!("the audit trail dates '{name}' at {at}, which is no time"));
    }
    if let Some(created_at) = &user.created_at {
        bail!("'{name}' is known to be from {created_at}, which is never changed");
    }
    bail!(
        "the audit trail doesn't tell when '{name}' was created: {}",
        left_out(user, evidence)
    )
}

/// The account and the etag its record was read at, past any cache: what is
/// decided on it is who has the name now.
async fn account(ctx: &AppContext, username: &str) -> Result<(User, String)> {
    access::validate_username(username)?;
    match access::get_user(ctx.latest_backend().as_ref(), &ctx.cipher, username).await? {
        (Some(user), Some(etag)) => Ok((user, etag)),
        _ => bail!("no account is called '{username}'"),
    }
}

async fn save(ctx: &AppContext, user: User, etag: &str, since: u64, by: &str, evidence: &Evidence) -> Result<()> {
    let name = user.username.clone();
    let detail = format!("since={} by={by} uid={}", format_unix_secs(since), user.uid);
    unchanged_since_read(vouch::vouch(ctx, user, etag, since, evidence).await?)?;
    record(ctx, "user.vouch", &name, detail).await
}

fn unchanged_since_read(cas: Cas) -> Result<()> {
    match cas {
        Cas::Ok => Ok(()),
        Cas::Conflict => bail!("the account changed meanwhile, nothing was saved: run it again"),
    }
}

async fn record(ctx: &AppContext, action: &str, username: &str, detail: String) -> Result<()> {
    let backend = ctx.backend();
    audit::try_record(
        backend.as_ref(),
        &ctx.cipher,
        &operator::actor(),
        action,
        username,
        Some(detail),
    )
    .await
    .with_context(|| format!("the change to '{username}' was saved, but not written to the audit trail"))
}

/// A day alone is its last second: the account may be from any time in it.
fn parse_since(given: &str) -> Result<u64> {
    let stamp = match given.len() {
        10 => format!("{given}T23:59:59Z"),
        _ => given.to_string(),
    };
    seconds(&stamp).context("--since takes a date, YYYY-MM-DD, or a time in UTC, YYYY-MM-DDTHH:MM:SSZ")
}

/// `None` for a stamp [`format_unix_secs`] wouldn't write, such as February 30.
fn seconds(stamp: &str) -> Option<u64> {
    let secs = u64::try_from(to_unix(stamp)?).ok()?;
    (format_unix_secs(secs) == stamp).then_some(secs)
}
