//! `gq issue time`: the time logged on an issue, each entry one person's own.

use super::super::tracker::{Numbered, nothing_to_change};
use super::super::{Ctx, duration, insert};
use crate::cli::{ConfirmArgs, PageArgs, WriteArgs, outcome};
use crate::client::Client;
use crate::error::Result;
use crate::output;
use crate::paging;
use clap::Subcommand;
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Log time of your own on an issue
    #[command(after_help = "\
DURATION is 1h30m, 2h, 1.5h, 1,5h or 90m, from 1 minute to 24 hours. --date is the day it was
spent; without it, today in UTC. Developers and the issue's assignees may log time.

Examples:
  gq issue time add -R team/api 12 1h30m
  gq issue time add -R team/api 12 45m --date 2026-12-30 --note \"review\"")]
    Add {
        #[command(flatten)]
        issue: Numbered,
        #[arg(value_name = "DURATION", value_parser = duration::parse)]
        minutes: u32,
        /// The day it was spent, YYYY-MM-DD (default: today in UTC)
        #[arg(long, value_name = "DATE")]
        date: Option<String>,
        /// At most 500 bytes
        #[arg(long)]
        note: Option<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// The totals of an issue and the entries you may read, in the order logged
    #[command(after_help = "\
The totals are of everybody's time. A developer is given every entry, anyone else their own.

Example:
  gq issue time list -R team/api 12 --json")]
    List {
        #[command(flatten)]
        issue: Numbered,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Change an entry of your own
    #[command(after_help = "\
ENTRY is the id `time list` shows. What isn't given stays as it is; --note \"\" clears the note.

Example:
  gq issue time edit -R team/api 12 ENTRY --time 2h")]
    Edit {
        #[command(flatten)]
        issue: Numbered,
        /// The entry's id
        entry: String,
        #[arg(long = "time", value_name = "DURATION", value_parser = duration::parse)]
        minutes: Option<u32>,
        #[arg(long, value_name = "DATE")]
        date: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Delete your entry, or anyone's as a developer (asks first; --yes to skip)
    #[command(after_help = "Example:\n  gq issue time delete -R team/api 12 ENTRY --yes")]
    Delete {
        #[command(flatten)]
        issue: Numbered,
        /// The entry's id
        entry: String,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
}

async fn time_url(client: &Client, issue: &Numbered, entry: Option<&str>) -> Result<Url> {
    let number = issue.number.to_string();
    let mut segments = vec!["issues", number.as_str(), "time"];
    segments.extend(entry);
    client.repo_resource(&issue.repo.repo, &segments).await
}

pub async fn run(command: Command, ctx: &Ctx, client: &Client) -> Result<()> {
    match command {
        Command::Add {
            issue,
            minutes,
            date,
            note,
            write,
        } => {
            let day = date.unwrap_or_else(today);
            let mut fields = Map::new();
            fields.insert("minutes".into(), json!(minutes));
            fields.insert("day".into(), json!(day));
            insert(&mut fields, "note", note.map(Value::from));
            let url = time_url(client, &issue, None).await?;
            let answer = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out
                .show(&answer, |entry| done(&write, "Logged", "Would log", entry));
        }
        Command::List { issue, page } => {
            let url = time_url(client, &issue, None).await?;
            let body = paging::list(client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, entries);
            ctx.out.more(&body);
        }
        Command::Edit {
            issue,
            entry,
            minutes,
            date,
            note,
            write,
        } => {
            let mut fields = Map::new();
            insert(&mut fields, "minutes", minutes.map(Value::from));
            insert(&mut fields, "day", date.map(Value::from));
            insert(&mut fields, "note", note.map(Value::from));
            if fields.is_empty() {
                return Err(nothing_to_change("--time, --date or --note"));
            }
            let url = time_url(client, &issue, Some(&entry)).await?;
            let answer = client
                .write(Method::PATCH, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out
                .show(&answer, |entry| done(&write, "Updated", "Would update", entry));
        }
        Command::Delete {
            issue,
            entry,
            confirm,
            write,
        } => {
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!(
                    "Delete time entry {entry} on #{} of {}",
                    issue.number, issue.repo.repo
                ))?;
            }
            let url = time_url(client, &issue, Some(&entry)).await?;
            let answer = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out
                .show(&answer, |entry| done(&write, "Deleted", "Would delete", entry));
        }
    }
    Ok(())
}

fn done(write: &WriteArgs, done: &str, would: &str, entry: &Value) -> String {
    let id = match entry["id"].as_str() {
        Some(_) => format!(" (entry {})", output::field(entry, "id")),
        None => String::new(),
    };
    // What the server answers of one that it couldn't read.
    if entry["minutes"] == 0 {
        let what = outcome(write, done, would);
        return format!("{what} a damaged entry on #{}{id}", output::field(entry, "issue"));
    }
    format!(
        "{} {} on #{} for {}{id}",
        outcome(write, done, would),
        spent(entry, "minutes"),
        output::field(entry, "issue"),
        output::field(entry, "day")
    )
}

fn spent(body: &Value, key: &str) -> String {
    body[key].as_u64().map_or_else(|| "-".to_string(), duration::show)
}

fn entries(body: &Value) -> String {
    let rows: Vec<Vec<String>> = output::items(body)
        .iter()
        .map(|entry| {
            vec![
                output::field(entry, "id"),
                output::field(entry, "day"),
                output::field(entry, "user"),
                spent(entry, "minutes"),
                // A line break in a note would start what reads as another row.
                output::field(entry, "note").replace('\n', " "),
            ]
        })
        .collect();
    format!(
        "Spent: {}   Estimated: {}\n{}",
        spent(body, "time_spent"),
        spent(body, "time_estimate"),
        output::table(&["ID", "DAY", "USER", "TIME", "NOTE"], &rows)
    )
}

/// Today in UTC: the standard library knows no time zone.
fn today() -> String {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    // Howard Hinnant's `civil_from_days`: eras of 400 years from 0000-03-01.
    let days = since.as_secs() / 86_400 + 719_468;
    let (era, of_era) = (days / 146_097, days % 146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let from_march = (5 * of_year + 2) / 153;
    let day = of_year - (153 * from_march + 2) / 5 + 1;
    let month = if from_march < 10 {
        from_march + 3
    } else {
        from_march - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}
