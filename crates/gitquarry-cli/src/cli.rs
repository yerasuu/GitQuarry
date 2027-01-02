//! The command line: the top-level parser and the argument groups several
//! commands share. Each command family declares its own subcommands in its
//! module under [`crate::commands`].

use crate::client::RepoName;
use crate::commands::{
    api, auth, board, code, group, issue, mcp, milestone, mr, notifications, refs, release, repo, rules, search, token,
    tracker_settings, user, webhook,
};
use crate::error::EXIT_CODES_HELP;
use clap::{Args, Parser, Subcommand};

const ABOUT: &str = "Work with a GitQuarry server from the command line: repos, code, merge requests, releases, issues, milestones, users and groups.";

const LONG_ABOUT: &str = "\
Work with a GitQuarry server from the command line: repos, code, merge requests, releases,
users and groups.

Built to be driven by scripts and AI agents as much as by people: every command takes
--json and then prints exactly one JSON document on stdout (the server's answer), lists
are paged with --limit/--cursor (or --all), code is read and searched without a clone,
and nothing ever prompts unless stdin is a terminal.

Server: --host, else GQ_HOST, else the host last logged in to.
Token:  GQ_TOKEN, else the token `gq auth login` stored for that host
        in the system keyring, or without one in $XDG_CONFIG_HOME/gq/hosts.toml
        (~/.config/gq/hosts.toml), mode 0600. On Windows, in Credential Manager only,
        with the host list in %APPDATA%\\gq\\hosts.toml.
Repo:   -R/--repo namespace/name, else GQ_REPO.";

const EXAMPLES: &str = "\
Examples:
  gq auth login --host https://git.example.com --web
  echo \"$TOKEN\" | gq auth login --host https://git.example.com --with-token
  gq code cat -R team/api src/main.rs --lines 1:80
  gq code search -R team/api \"fn handler\" --json
  gq search \"fix login\" --type merges --status all
  gq mr create -R team/api --source fix-login --target main --title \"Fix login\"
  gq mr merge -R team/api 12 --strategy squash --yes
  gq issue list -R team/api --q \"is:open label:bug\" --json
  gq issue create -R team/api --title \"Login fails\" --body-file steps.md";

#[derive(Debug, Parser)]
#[command(
    name = "gq",
    version,
    about = ABOUT,
    long_about = LONG_ABOUT,
    after_help = format!("{EXAMPLES}\n\n{EXIT_CODES_HELP}"),
    propagate_version = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Args)]
pub struct Global {
    /// Server URL, such as https://git.example.com
    #[arg(long, global = true, env = "GQ_HOST", hide_env_values = true, value_name = "URL")]
    pub host: Option<String>,
    /// Print one JSON document on stdout: the server's answer, or {"error": {...}}
    #[arg(long, global = true)]
    pub json: bool,
    /// Allow plain http:// to a host other than localhost (the token travels in clear)
    #[arg(long, global = true)]
    pub allow_http: bool,
    /// Print each request and its status on stderr (never the token)
    #[arg(short, long, global = true)]
    pub verbose: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Log in, check and log out
    #[command(subcommand)]
    Auth(auth::Command),
    /// List, view, create, fork and edit repos
    #[command(subcommand)]
    Repo(repo::Command),
    /// Read a repo without cloning it (tree, cat, log, diff, search) and commit to a branch
    #[command(subcommand)]
    Code(code::Command),
    /// Create and delete branches
    #[command(subcommand)]
    Branch(refs::BranchCommand),
    /// Create and delete tags
    #[command(subcommand)]
    Tag(refs::TagCommand),
    /// A repo's rules: default branch, protected branches and tags, signatures, reviewers, LFS limit, topics
    #[command(subcommand)]
    Rules(rules::Command),
    /// A repo's webhooks: list and delete them
    #[command(subcommand)]
    Webhook(webhook::Command),
    /// Merge requests: list, view, create, comment, review, edit, merge
    #[command(subcommand)]
    Mr(mr::Command),
    /// Releases and their assets
    #[command(subcommand)]
    Release(release::Command),
    /// Search across the token's repos: repos, merge requests, commits, or one repo's code
    Search(search::Args),
    /// Tokens: list and view yours, add the repos this one created, read its audit trail, narrow, renew or revoke
    #[command(subcommand)]
    Token(token::Command),
    /// Users: look one up, your preferences, and for instance admins create, edit and delete
    #[command(subcommand)]
    User(user::Command),
    /// Groups: list, view, create, edit, delete and manage members
    #[command(subcommand)]
    Group(group::Command),
    /// Issues: list, view, create, edit, close, reopen, comment and batch
    #[command(subcommand)]
    Issue(issue::Command),
    /// What you were told of: issues that mention you, are assigned to you or that you follow
    #[command(subcommand)]
    Notifications(notifications::Command),
    /// Milestones: list, view, create, edit, close and reopen
    #[command(subcommand)]
    Milestone(milestone::Command),
    /// The kanban board: show it, manage its columns, add, move and remove cards
    #[command(subcommand)]
    Board(board::Command),
    /// What a repo's issues can be: labels, states, priorities and kinds
    #[command(subcommand)]
    TrackerSettings(tracker_settings::Command),
    /// Call any /_api/v1 endpoint and print its raw JSON; `gq api spec` prints the OpenAPI document,
    /// `gq api batch` runs several GETs in one request
    Api(api::Args),
    /// Serve tools for code, merge requests and issues to an AI client over stdio, as an MCP server;
    /// read-only unless --allow-write
    #[command(after_help = mcp::HELP)]
    Mcp(mcp::Args),
    /// Print a shell completion script
    #[command(
        after_help = "Examples:\n  gq completion bash > ~/.local/share/bash-completion/completions/gq\n  gq completion zsh > \"${fpath[1]}/_gq\""
    )]
    Completion { shell: clap_complete::Shell },
}

/// The repo a command acts on.
#[derive(Debug, Args)]
pub struct RepoArg {
    /// The repo, as namespace/name
    #[arg(
        short = 'R',
        long = "repo",
        env = "GQ_REPO",
        hide_env_values = true,
        value_name = "NAMESPACE/NAME"
    )]
    pub repo: RepoName,
}

/// What every command that changes data takes.
#[derive(Debug, Args)]
pub struct WriteArgs {
    /// Check everything and print what would happen, changing nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Key that makes a retry of this exact write safe (default: a fresh one per run)
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

/// The line a write's report starts with.
pub fn outcome(write: &WriteArgs, done: &str, would: &str) -> String {
    if write.dry_run {
        format!("Dry run, nothing changed. {would}")
    } else {
        done.to_string()
    }
}

/// The version an edit is held to.
#[derive(Debug, Args)]
pub struct IfMatchArgs {
    /// Apply only if the item is still at this version (the `etag` of its `view`);
    /// a newer one is exit 5 with code edit_conflict or precondition_failed and nothing is written
    #[arg(long, value_name = "VERSION")]
    pub if_match: Option<String>,
}

/// Confirmation for a command that can't be undone.
#[derive(Debug, Args)]
pub struct ConfirmArgs {
    /// Don't ask; required when stdin is not a terminal
    #[arg(short = 'y', long)]
    pub yes: bool,
}

/// Paging of a list.
#[derive(Debug, Args)]
pub struct PageArgs {
    /// Items per page (the server caps it, usually at 100)
    #[arg(long, value_name = "N")]
    pub limit: Option<u32>,
    /// Resume from a previous page's next_cursor
    #[arg(long, value_name = "CURSOR")]
    pub cursor: Option<String>,
    /// Follow next_cursor and print every page as one list (stops at 1000 items)
    #[arg(long)]
    pub all: bool,
}

/// A text body given inline or read from a file (`-` for stdin).
#[derive(Debug, Args)]
pub struct BodyArgs {
    /// The text
    #[arg(short = 'b', long, conflicts_with = "body_file")]
    pub body: Option<String>,
    /// Read the text from a file, or - for stdin
    #[arg(short = 'F', long, value_name = "FILE")]
    pub body_file: Option<String>,
}
