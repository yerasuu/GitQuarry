mod commit;

use super::Ctx;
use crate::cli::{PageArgs, RepoArg};
use crate::client::{Client, append_query};
use crate::error::Result;
use crate::output;
use crate::paging;
use clap::Subcommand;
use reqwest::Url;
use std::str::FromStr;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List a directory (the repo root by default)
    #[command(
        after_help = "Examples:\n  gq code tree -R team/api\n  gq code tree -R team/api src/handlers --rev v1.2.0 --json"
    )]
    Tree {
        #[command(flatten)]
        repo: RepoArg,
        /// Directory, from the repo root
        path: Option<String>,
        /// Branch, tag or commit (default: the default branch)
        #[arg(long)]
        rev: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Print a file, or some of its lines
    #[command(after_help = "\
A large file comes back cut on a line boundary; gq then says on stderr which
--lines to ask for next (with --json: \"truncated\": true and \"end_line\").

Examples:
  gq code cat -R team/api README.md
  gq code cat -R team/api src/main.rs --lines 120:180
  gq code cat -R team/api src/main.rs --rev main --json")]
    Cat {
        #[command(flatten)]
        repo: RepoArg,
        /// File, from the repo root
        path: String,
        /// Branch, tag or commit (default: the default branch)
        #[arg(long)]
        rev: Option<String>,
        /// Lines A to B, 1-based and inclusive: A:B, A: (to the end), :B, or A alone
        #[arg(long, value_name = "A:B")]
        lines: Option<Lines>,
    },
    /// List commits, newest first
    #[command(
        after_help = "Examples:\n  gq code log -R team/api --limit 10\n  gq code log -R team/api src/auth.rs --since v1.0.0 --json"
    )]
    Log {
        #[command(flatten)]
        repo: RepoArg,
        /// Only commits touching this path
        path: Option<String>,
        /// Start from this branch, tag or commit (default: the default branch)
        #[arg(long)]
        rev: Option<String>,
        /// Leave out commits reachable from this revision
        #[arg(long)]
        since: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Show what changed between two revisions
    #[command(
        after_help = "Examples:\n  gq code diff -R team/api --base main --rev fix-login\n  gq code diff -R team/api --base v1.0.0 src/ --json"
    )]
    Diff {
        #[command(flatten)]
        repo: RepoArg,
        /// The old side: branch, tag or commit
        #[arg(long)]
        base: String,
        /// The new side (default: the default branch)
        #[arg(long)]
        rev: Option<String>,
        /// Only this path
        path: Option<String>,
    },
    /// Find lines containing a fixed string
    #[command(
        after_help = "Examples:\n  gq code search -R team/api \"fn login\"\n  gq code search -R team/api todo src/ --ignore-case --json"
    )]
    Search {
        #[command(flatten)]
        repo: RepoArg,
        /// The text to find (a fixed string, not a pattern)
        query: String,
        /// Only under this path
        path: Option<String>,
        /// Branch, tag or commit (default: the default branch)
        #[arg(long)]
        rev: Option<String>,
        /// Match regardless of case
        #[arg(short = 'i', long)]
        ignore_case: bool,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Commit local files to a branch, without a clone
    #[command(after_help = "\
Only to a branch that is neither the default one nor protected: those take
changes through a merge request (`gq mr create`), and the server answers 403
(exit 3). The commit's author is you, its committer the server, which signs it.
Without --base, gq sends the branch's head it reads now; a branch that moved
since --base is refused (exit 5, code stale_head). At most 100 changes and
1 MiB per file.

Examples:
  gq code commit -R team/api --branch fix-login --put src/auth.rs=./auth.rs -m \"Fix login redirect\"
  gq code commit -R team/api --branch docs --create-branch --put README.md=README.md --delete old.md -m \"Docs\" --dry-run
  gq code commit -R team/api --branch fix-login --base 3f2c9e1d... --move src/a.rs=src/b.rs -m \"Rename\" --json")]
    Commit(commit::CommitArgs),
}

/// `--lines`: a 1-based inclusive range, either end open.
#[derive(Debug, Clone, Copy)]
pub struct Lines {
    start: Option<u64>,
    end: Option<u64>,
}

impl FromStr for Lines {
    type Err = String;

    fn from_str(raw: &str) -> std::result::Result<Lines, String> {
        let bad = || format!("`{raw}` is not a line range; write A:B, A:, :B or A (lines from 1)");
        let number = |s: &str| -> std::result::Result<Option<u64>, String> {
            if s.is_empty() {
                return Ok(None);
            }
            s.parse().ok().filter(|n| *n >= 1).map(Some).ok_or_else(bad)
        };
        let (start, end) = match raw.split_once(':') {
            Some((a, b)) => (number(a)?, number(b)?),
            None => {
                let line = number(raw)?.ok_or_else(bad)?;
                (Some(line), Some(line))
            }
        };
        if let (Some(a), Some(b)) = (start, end)
            && a > b
        {
            return Err(bad());
        }
        Ok(Lines { start, end })
    }
}

async fn code_url(client: &Client, op: &str, repo: &RepoArg, pairs: &[(&str, Option<&str>)]) -> Result<Url> {
    let mut url = client.repo_resource(&repo.repo, &[op]).await?;
    append_query(&mut url, pairs);
    Ok(url)
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::Commit(args) => commit::run(args, &client, ctx.out).await?,
        Command::Tree { repo, path, rev, page } => {
            let url = code_url(
                &client,
                "tree",
                &repo,
                &[("path", path.as_deref()), ("rev", rev.as_deref())],
            )
            .await?;
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|entry| {
                        let kind = output::field(entry, "type");
                        let mut path = output::field(entry, "path");
                        if kind == "tree" {
                            path.push('/');
                        }
                        let size = entry["size"].as_u64().map_or_else(String::new, |s| s.to_string());
                        vec![kind, size, path]
                    })
                    .collect();
                output::table(&["TYPE", "SIZE", "PATH"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::Cat { repo, path, rev, lines } => {
            let start = lines.and_then(|l| l.start).map(|n| n.to_string());
            let end = lines.and_then(|l| l.end).map(|n| n.to_string());
            let url = code_url(
                &client,
                "blob",
                &repo,
                &[
                    ("path", Some(&path)),
                    ("rev", rev.as_deref()),
                    ("start", start.as_deref()),
                    ("end", end.as_deref()),
                ],
            )
            .await?;
            let body = client.get(url).await?;
            if ctx.out.json {
                output::json(&body);
                return Ok(());
            }
            if body["binary"].as_bool() == Some(true) {
                ctx.out.note(&format!(
                    "{path} is a binary file of {} bytes; there is no text to show",
                    output::field(&body, "size")
                ));
                return Ok(());
            }
            output::raw(body["content"].as_str().unwrap_or_default().as_bytes())?;
            if body["truncated"].as_bool() == Some(true) {
                let next = body["end_line"].as_u64().map_or(1, |n| n + 1);
                ctx.out.note(&format!(
                    "output cut at line {} of {}; continue with --lines {next}:",
                    output::field(&body, "end_line"),
                    output::field(&body, "lines")
                ));
            }
        }
        Command::Log {
            repo,
            path,
            rev,
            since,
            page,
        } => {
            let url = code_url(
                &client,
                "commits",
                &repo,
                &[
                    ("path", path.as_deref()),
                    ("rev", rev.as_deref()),
                    ("since", since.as_deref()),
                ],
            )
            .await?;
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                output::items(body)
                    .iter()
                    .map(|commit| {
                        format!(
                            "{}  {}  {}  {}\n",
                            output::short(commit["sha"].as_str().unwrap_or_default()),
                            output::field(commit, "date"),
                            output::field(&commit["author"], "name"),
                            output::field(commit, "subject")
                        )
                    })
                    .collect()
            });
            ctx.out.more(&body);
        }
        Command::Diff { repo, base, rev, path } => {
            let url = code_url(
                &client,
                "diff",
                &repo,
                &[
                    ("base", Some(&base)),
                    ("rev", rev.as_deref()),
                    ("path", path.as_deref()),
                ],
            )
            .await?;
            let body = client.get(url).await?;
            if ctx.out.json {
                output::json(&body);
                return Ok(());
            }
            output::raw(body["patch"].as_str().unwrap_or_default().as_bytes())?;
            let binary: Vec<&str> = body["files"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter(|f| f["binary"].as_bool() == Some(true))
                .filter_map(|f| f["path"].as_str())
                .collect();
            if !binary.is_empty() {
                ctx.out.note(&format!("binary files changed: {}", binary.join(", ")));
            }
            if body["truncated"].as_bool() == Some(true) {
                ctx.out
                    .note("the diff was cut at the server's size cap; pass a narrower path to see the rest");
            }
        }
        Command::Search {
            repo,
            query,
            path,
            rev,
            ignore_case,
            page,
        } => {
            let url = code_url(
                &client,
                "search",
                &repo,
                &[
                    ("q", Some(&query)),
                    ("path", path.as_deref()),
                    ("rev", rev.as_deref()),
                    ("ignore_case", ignore_case.then_some("true")),
                ],
            )
            .await?;
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                output::items(body)
                    .iter()
                    .map(|hit| {
                        format!(
                            "{}:{}:{}\n",
                            output::field(hit, "path"),
                            output::field(hit, "line"),
                            output::field(hit, "text")
                        )
                    })
                    .collect()
            });
            ctx.out.more(&body);
            if body["truncated"].as_bool() == Some(true) {
                ctx.out
                    .note("more lines match than the server scans; narrow the path or the query to reach them");
            }
        }
    }
    Ok(())
}
