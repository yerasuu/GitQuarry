//! `gq branch` and `gq tag`: creating and deleting the two kinds of ref.

use super::Ctx;
use crate::cli::{ConfirmArgs, RepoArg, WriteArgs, outcome};
use crate::error::Result;
use crate::output;
use clap::{Args, Subcommand};
use reqwest::Method;
use serde_json::{Map, Value, json};

#[derive(Debug, Args)]
pub struct CreateArgs {
    #[command(flatten)]
    repo: RepoArg,
    name: String,
    /// Branch, tag or commit to create it at
    #[arg(long, value_name = "REV")]
    target: String,
    #[command(flatten)]
    write: WriteArgs,
}

#[derive(Debug, Args)]
pub struct DeleteArgs {
    #[command(flatten)]
    repo: RepoArg,
    name: String,
    /// Delete it only while it is still at this full sha; otherwise exit 5 with code stale_head
    #[arg(long, value_name = "SHA")]
    sha: Option<String>,
    #[command(flatten)]
    confirm: ConfirmArgs,
    #[command(flatten)]
    write: WriteArgs,
}

#[derive(Debug, Subcommand)]
pub enum BranchCommand {
    /// Create a branch (needs refs:write)
    #[command(
        after_help = "Examples:\n  gq branch create -R team/api fix-login --target main\n  gq branch create -R team/api release/1.2 --target v1.2.0 --dry-run"
    )]
    Create(CreateArgs),
    /// Delete a branch, never the default nor a protected one (needs refs:write; asks first; --yes to skip)
    #[command(
        after_help = "Examples:\n  gq branch delete -R team/api fix-login --dry-run\n  gq branch delete -R team/api fix-login --yes"
    )]
    Delete(DeleteArgs),
}

#[derive(Debug, Subcommand)]
pub enum TagCommand {
    /// Create a lightweight tag (needs refs:write)
    #[command(
        after_help = "Examples:\n  gq tag create -R team/api v1.2.0 --target main\n  gq tag create -R team/api nightly/2026-12-30 --target main --json"
    )]
    Create(CreateArgs),
    /// Delete a tag, never a protected one nor one with a release (needs refs:write; asks first; --yes to skip)
    #[command(
        after_help = "Examples:\n  gq tag delete -R team/api v1.2.0-rc1 --dry-run\n  gq tag delete -R team/api v1.2.0-rc1 --yes"
    )]
    Delete(DeleteArgs),
}

pub async fn branch(command: BranchCommand, ctx: &Ctx) -> Result<()> {
    match command {
        BranchCommand::Create(args) => create(args, ctx, "branch", "branches").await,
        BranchCommand::Delete(args) => delete(args, ctx, "branch", "branches").await,
    }
}

pub async fn tag(command: TagCommand, ctx: &Ctx) -> Result<()> {
    match command {
        TagCommand::Create(args) => create(args, ctx, "tag", "tags").await,
        TagCommand::Delete(args) => delete(args, ctx, "tag", "tags").await,
    }
}

async fn create(args: CreateArgs, ctx: &Ctx, noun: &str, collection: &str) -> Result<()> {
    let client = ctx.client()?;
    let url = client.repo_resource(&args.repo.repo, &[collection]).await?;
    let fields = json!({ "name": args.name, "target": args.target });
    let body = client.write(Method::POST, url, Some(&fields), &args.write).await?;
    ctx.out.show(&body, |made| {
        report(made, &outcome(&args.write, "Created", "Would create"), noun, " at")
    });
    Ok(())
}

async fn delete(args: DeleteArgs, ctx: &Ctx, noun: &str, collection: &str) -> Result<()> {
    let client = ctx.client()?;
    if !args.confirm.yes && !args.write.dry_run {
        output::confirm(&format!("Delete {noun} {} of {}", args.name, args.repo.repo))?;
    }
    // The name is one segment, a `/` in it encoded.
    let url = client.repo_resource(&args.repo.repo, &[collection, &args.name]).await?;
    let mut fields = Map::new();
    if let Some(sha) = args.sha {
        fields.insert("sha".into(), json!(sha));
    }
    let body = client
        .write(Method::DELETE, url, Some(&Value::Object(fields)), &args.write)
        .await?;
    ctx.out.show(&body, |gone| {
        report(
            gone,
            &outcome(&args.write, "Deleted", "Would delete"),
            noun,
            ", which was at",
        )
    });
    Ok(())
}

fn report(body: &Value, outcome: &str, noun: &str, at: &str) -> String {
    let (name, sha) = (output::field(body, "name"), output::field(body, "sha"));
    format!("{outcome} {noun} {name}{at} {sha}")
}
