//! One module per command family, each with its clap subcommands and the
//! code that runs them.

pub mod auth;
pub mod code;
pub mod repo;

use crate::cli::{Cli, Command, Global};
use crate::client::Client;
use crate::config;
use crate::error::Result;
use crate::output::Output;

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
    }
}
