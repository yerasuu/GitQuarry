//! `gq rules`: what a repo's settings pages hold but for its description,
//! visibility and archived state, which are `gq repo edit`'s.

use super::Ctx;
use crate::cli::{RepoArg, WriteArgs, outcome};
use crate::error::{Error, Result};
use crate::output;
use clap::{Args, Subcommand};
use reqwest::Method;
use serde_json::{Map, Value, json};

#[derive(Debug, Args)]
pub struct EditArgs {
    #[command(flatten)]
    repo: RepoArg,
    /// Branches nobody force-pushes or deletes, and only the repo's owners push to
    #[arg(long, value_delimiter = ',', value_name = "BRANCH,...")]
    protected_branches: Option<Vec<String>>,
    /// Tags nobody moves or deletes
    #[arg(long, value_delimiter = ',', value_name = "TAG,...")]
    protected_tags: Option<Vec<String>>,
    /// Branches that take only commits signed with a registered key
    #[arg(long, value_delimiter = ',', value_name = "BRANCH,...")]
    signed_branches: Option<Vec<String>>,
    /// Who must approve every merge request
    #[arg(long, value_delimiter = ',', value_name = "USER,...")]
    reviewers: Option<Vec<String>>,
    /// Refuse pushes with a larger file outside LFS, such as 50M; \"\" for no limit
    #[arg(long, value_name = "SIZE")]
    lfs_max_blob_size: Option<String>,
    /// Lowercase letters, digits and - in each
    #[arg(long, value_delimiter = ',', value_name = "TOPIC,...")]
    topics: Option<Vec<String>>,
    /// Whether new repos can be made from this one
    #[arg(long, value_name = "true|false")]
    template: Option<bool>,
    #[command(flatten)]
    write: WriteArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show a repo's rules (needs rules:write)
    #[command(after_help = "Examples:\n  gq rules view -R team/api\n  gq rules view -R team/api --json")]
    View {
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Change a repo's rules (needs rules:write)
    ///
    /// Each list replaces the whole one, so name what is to stay too; pass \"\"
    /// to empty it. What isn't given stays as it is. Taking a protected branch or tag,
    /// a signed branch or a reviewer off, or lifting or raising the LFS limit, needs an
    /// owner of the repo or of its group, not by a grant on the repo alone, and a token
    /// whose ceiling is owner.
    #[command(
        after_help = "Examples:\n  gq rules edit -R team/api --protected-branches main,release --reviewers bob\n  gq rules edit -R team/api --lfs-max-blob-size 50M --dry-run\n  gq rules edit -R team/api --protected-tags \"\""
    )]
    Edit(EditArgs),
    /// Change a repo's default branch to another it has (needs rules:write)
    ///
    /// It needs an owner of the repo or of its group, not by a grant on the repo alone,
    /// and a token whose ceiling is owner.
    #[command(after_help = "Examples:\n  gq rules default-branch -R team/api develop")]
    DefaultBranch {
        #[command(flatten)]
        repo: RepoArg,
        branch: String,
        #[command(flatten)]
        write: WriteArgs,
    },
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::View { repo } => {
            let url = client.repo_resource(&repo.repo, &["rules"]).await?;
            let body = client.get(url).await?;
            ctx.out.show(&body, describe);
        }
        Command::Edit(args) => {
            let fields = changed(&args);
            if fields.is_empty() {
                return Err(Error::usage("nothing to change").with_hint("`gq rules edit --help` lists the rules"));
            }
            let url = client.repo_resource(&args.repo.repo, &["rules"]).await?;
            let body = client
                .write(Method::PATCH, url, Some(&Value::Object(fields)), &args.write)
                .await?;
            ctx.out.show(&body, |rules| {
                let done = outcome(&args.write, "Updated", "Would update");
                format!("{done} the rules of {}\n\n{}", args.repo.repo, describe(rules))
            });
        }
        Command::DefaultBranch { repo, branch, write } => {
            let url = client.repo_resource(&repo.repo, &["default-branch"]).await?;
            let fields = json!({ "default_branch": branch });
            let body = client.write(Method::PATCH, url, Some(&fields), &write).await?;
            ctx.out.show(&body, |set| {
                let done = outcome(&write, "Set", "Would set");
                let branch = output::field(set, "default_branch");
                format!("{done} the default branch of {} to {branch}", repo.repo)
            });
        }
    }
    Ok(())
}

fn changed(args: &EditArgs) -> Map<String, Value> {
    let mut fields = Map::new();
    for (key, names) in [
        ("protected_branches", &args.protected_branches),
        ("protected_tags", &args.protected_tags),
        ("require_signed_commits", &args.signed_branches),
        ("required_reviewers", &args.reviewers),
        ("topics", &args.topics),
    ] {
        if let Some(names) = names {
            // `""` is one empty name, and so is what a trailing comma leaves.
            let names = names.iter().map(|name| name.trim()).filter(|name| !name.is_empty());
            fields.insert(key.to_string(), names.map(Value::from).collect());
        }
    }
    if let Some(size) = &args.lfs_max_blob_size {
        fields.insert("lfs_max_blob_size".to_string(), json!(size));
    }
    if let Some(template) = args.template {
        fields.insert("is_template".to_string(), json!(template));
    }
    fields
}

fn describe(rules: &Value) -> String {
    [
        format!("Protected branches: {}", output::list(rules, "protected_branches")),
        format!("Protected tags:     {}", output::list(rules, "protected_tags")),
        format!("Signed branches:    {}", output::list(rules, "require_signed_commits")),
        format!("Required reviewers: {}", output::list(rules, "required_reviewers")),
        format!("LFS limit:          {}", output::field(rules, "lfs_max_blob_size")),
        format!("Topics:             {}", output::list(rules, "topics")),
        format!("Template:           {}", output::field(rules, "is_template")),
    ]
    .join("\n")
}
