//! One module per command family, each with its clap subcommands and the
//! code that runs them.

pub mod api;
pub mod auth;
pub mod board;
pub mod code;
mod duration;
pub mod group;
pub mod issue;
pub mod mcp;
pub mod milestone;
pub mod mr;
pub mod notifications;
pub mod refs;
pub mod release;
pub mod repo;
pub mod repo_member;
pub mod rules;
pub mod search;
pub mod token;
mod tracker;
pub mod tracker_settings;
pub mod user;
mod web_login;
pub mod webhook;

use crate::cli::{BodyArgs, Cli, Command, Global};
use crate::client::Client;
use crate::config;
use crate::error::{Error, Result};
use crate::output::{self, Output};
use clap::CommandFactory;
use serde_json::{Map, Value, json};
use std::io::Read;

/// What every command runs with.
pub struct Ctx {
    pub global: Global,
    pub out: Output,
}

impl Ctx {
    /// A client for the configured host and token.
    pub fn client(&self) -> Result<Client> {
        let credentials = config::resolve(self.global.host.as_deref(), self.global.allow_http)?;
        Client::new(&credentials, self.out)
    }
}

pub async fn run(cli: Cli, out: Output) -> Result<()> {
    let ctx = Ctx {
        global: cli.global,
        out,
    };
    match cli.command {
        Command::Auth(command) => auth::run(command, &ctx).await,
        Command::Repo(command) => repo::run(command, &ctx).await,
        Command::Code(command) => code::run(command, &ctx).await,
        Command::Branch(command) => refs::branch(command, &ctx).await,
        Command::Tag(command) => refs::tag(command, &ctx).await,
        Command::Rules(command) => rules::run(command, &ctx).await,
        Command::Webhook(command) => webhook::run(command, &ctx).await,
        Command::Mr(command) => mr::run(command, &ctx).await,
        Command::Release(command) => release::run(command, &ctx).await,
        Command::Search(args) => search::run(args, &ctx).await,
        Command::Token(command) => token::run(command, &ctx).await,
        Command::User(command) => user::run(command, &ctx).await,
        Command::Group(command) => group::run(command, &ctx).await,
        Command::Issue(command) => issue::run(command, &ctx).await,
        Command::Notifications(command) => notifications::run(command, &ctx).await,
        Command::Milestone(command) => milestone::run(command, &ctx).await,
        Command::Board(command) => board::run(command, &ctx).await,
        Command::TrackerSettings(command) => tracker_settings::run(command, &ctx).await,
        Command::Api(args) => api::run(args, &ctx).await,
        Command::Mcp(args) => mcp::run(&args, &ctx).await,
        Command::Completion { shell } => {
            output::completion(shell, &mut Cli::command());
            Ok(())
        }
    }
}

/// The text `--body` gave, or `--body-file` holds (`-` reads stdin);
/// `None` when neither was given.
pub fn read_body(args: &BodyArgs) -> Result<Option<String>> {
    if let Some(body) = &args.body {
        return Ok(Some(body.clone()));
    }
    args.body_file.as_deref().map(read_text).transpose()
}

/// The text in `path`, or on stdin for `-`.
pub fn read_text(path: &str) -> Result<String> {
    if path == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| Error::io(format!("cannot read stdin: {e}")))?;
        return Ok(text);
    }
    std::fs::read_to_string(path).map_err(|e| Error::io(format!("cannot read {path}: {e}")))
}

pub fn insert(fields: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        fields.insert(key.to_string(), value);
    }
}

/// A `--labels`-style list, with `""` meaning the empty list.
pub fn names(list: Option<Vec<String>>) -> Option<Value> {
    list.map(|names| {
        json!(
            names
                .into_iter()
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .collect::<Vec<_>>()
        )
    })
}
