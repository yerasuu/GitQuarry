use super::Ctx;
use crate::cli::WriteArgs;
use crate::client::RepoName;
use crate::error::Result;
use crate::output;
use clap::{Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Tier {
    Reporter,
    Developer,
    Maintainer,
    Owner,
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Tier::Reporter => "reporter",
            Tier::Developer => "developer",
            Tier::Maintainer => "maintainer",
            Tier::Owner => "owner",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Name repos this token created or forked in its own scope (token with repo:admin)
    #[command(after_help = "\
Only repos this very token created or forked can be added; any other repo
answers not found. A repo the token already names is left as it is, so
repeating the command changes nothing. All or nothing, at most 32 repos per
call; a token names at most 256.

Examples:
  gq repo create scratch --json && gq token add-repo alice/scratch
  gq token add-repo alice/a alice/b --ceiling developer --dry-run --json")]
    AddRepo {
        /// The repos, as namespace/name
        #[arg(required = true, value_name = "NAMESPACE/NAME")]
        repos: Vec<RepoName>,
        /// Highest permission the token gets on them, capped by yours (default: owner)
        #[arg(long, value_enum, value_name = "TIER")]
        ceiling: Option<Tier>,
        #[command(flatten)]
        write: WriteArgs,
    },
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::AddRepo { repos, ceiling, write } => {
            let mut fields = Map::new();
            fields.insert("repos".into(), repos.iter().map(ToString::to_string).collect());
            if let Some(ceiling) = ceiling {
                fields.insert("ceiling".into(), json!(ceiling.as_str()));
            }
            let url = client.url(&["tokens", "self", "repos"])?;
            let body = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out.show(&body, |body| added(body, &write));
        }
    }
    Ok(())
}

fn added(body: &Value, write: &WriteArgs) -> String {
    let prefix = if write.dry_run { "Would be: " } else { "" };
    let rows: Vec<Vec<String>> = body["repos"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|repo| {
            let state = if repo["added"].as_bool() == Some(true) {
                "added"
            } else {
                "already named"
            };
            vec![
                output::field(repo, "repo"),
                output::field(repo, "ceiling"),
                state.into(),
            ]
        })
        .collect();
    format!(
        "{prefix}{} of {} repos named by the token\n\n{}",
        output::field(body, "named"),
        output::field(body, "max_named"),
        output::table(&["REPO", "CEILING", "STATE"], &rows)
    )
}
