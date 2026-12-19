use super::Ctx;
use crate::cli::PageArgs;
use crate::client::{RepoName, append_query};
use crate::error::Result;
use crate::output;
use crate::paging;
use clap::ValueEnum;
use serde_json::Value;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Kind {
    Repos,
    Merges,
    Commits,
    Code,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Repos => "repos",
            Kind::Merges => "merges",
            Kind::Commits => "commits",
            Kind::Code => "code",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Status {
    Open,
    Closed,
    All,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Closed => "closed",
            Status::All => "all",
        }
    }
}

#[derive(Debug, clap::Args)]
#[command(after_help = "\
Repos are matched on name, display name, description and topics; merge
requests on title, description or number (12 or #12); commits on the subjects
the server indexed after each push. Code isn't indexed across repos, so
--type code needs --repo. One request looks at a bounded number of repos: a
page can come back short with a cursor, which --all follows.

Examples:
  gq search parser
  gq search \"fix login\" --type merges --status all --json
  gq search \"fn handler\" --type code --repo team/api
  gq search release --type commits --namespace team --all")]
pub struct Args {
    /// The text to find (a fixed string ignoring case, not a pattern)
    query: String,
    /// What to search
    #[arg(short = 't', long = "type", value_enum, default_value = "repos")]
    kind: Kind,
    /// Only this repo, as namespace/name (required for --type code)
    #[arg(short = 'R', long, value_name = "NAMESPACE/NAME", required_if_eq("kind", "code"))]
    repo: Option<RepoName>,
    /// Only repos directly under this user or group
    #[arg(long)]
    namespace: Option<String>,
    /// Merge requests in this state (default: open)
    #[arg(long, value_enum)]
    status: Option<Status>,
    #[command(flatten)]
    page: PageArgs,
}

pub async fn run(args: Args, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    let repo = match &args.repo {
        Some(name) => Some(client.repo_uid(name).await?),
        None => None,
    };
    let mut url = client.url(&["search"])?;
    append_query(
        &mut url,
        &[
            ("type", Some(args.kind.as_str())),
            ("q", Some(&args.query)),
            ("repo", repo.as_deref()),
            ("namespace", args.namespace.as_deref()),
            ("status", args.status.map(Status::as_str)),
        ],
    );
    let body = paging::list(&client, &url, &args.page, ctx.out).await?;
    let kind = args.kind;
    ctx.out.show(&body, |body| {
        output::items(body).iter().map(|hit| line(kind, hit)).collect()
    });
    ctx.out.more(&body);
    if body["truncated"].as_bool() == Some(true) {
        ctx.out
            .note("more lines match than the server scans; narrow the query to reach them");
    }
    Ok(())
}

/// One hit as a line for a person.
fn line(kind: Kind, hit: &Value) -> String {
    match kind {
        Kind::Repos => format!(
            "{}  {}\n",
            output::field(hit, "full_name"),
            output::field(hit, "description")
        ),
        Kind::Merges => format!(
            "{}!{}  {}  {}\n",
            output::field(&hit["repo"], "full_name"),
            output::field(hit, "number"),
            output::field(hit, "status"),
            output::field(hit, "title")
        ),
        Kind::Commits => format!(
            "{}  {}  {}\n",
            output::field(&hit["repo"], "full_name"),
            output::short(hit["sha"].as_str().unwrap_or_default()),
            output::field(hit, "subject")
        ),
        Kind::Code => format!(
            "{}:{}:{}\n",
            output::field(hit, "path"),
            output::field(hit, "line"),
            output::field(hit, "text")
        ),
    }
}
