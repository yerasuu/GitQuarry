mod asset;

use super::{Ctx, read_text};
use crate::cli::{ConfirmArgs, PageArgs, RepoArg, WriteArgs, outcome};
use crate::client::Client;
use crate::error::{Error, Result};
use crate::output;
use crate::paging;
use clap::{Args, Subcommand};
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};

/// Release notes given inline or read from a file (`-` for stdin).
#[derive(Debug, Args)]
pub struct NotesArgs {
    /// Notes, in Markdown
    #[arg(short = 'n', long, conflicts_with = "notes_file")]
    notes: Option<String>,
    /// Read the notes from a file, or - for stdin
    #[arg(long, value_name = "FILE")]
    notes_file: Option<String>,
}

impl NotesArgs {
    fn read(&self) -> Result<Option<String>> {
        if let Some(notes) = &self.notes {
            return Ok(Some(notes.clone()));
        }
        self.notes_file.as_deref().map(read_text).transpose()
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List releases, newest first
    #[command(after_help = "Examples:\n  gq release list -R team/api\n  gq release list -R team/api --all --json")]
    List {
        #[command(flatten)]
        repo: RepoArg,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Show a release with its notes and assets
    #[command(
        after_help = "Examples:\n  gq release view -R team/api v1.2.0\n  gq release view -R team/api v1.2.0 --json"
    )]
    View {
        #[command(flatten)]
        repo: RepoArg,
        tag: String,
    },
    /// Publish a release of a tag, creating the tag at --target when it doesn't exist
    #[command(
        after_help = "Examples:\n  gq release create -R team/api v1.3.0 --target main --generate-notes\n  gq release create -R team/api v1.3.0-rc1 --prerelease --notes-file CHANGES.md"
    )]
    Create {
        #[command(flatten)]
        repo: RepoArg,
        tag: String,
        /// Branch, tag or commit to create the tag at (when the tag exists: checked to point there)
        #[arg(long, value_name = "REV")]
        target: Option<String>,
        /// Default: the tag
        #[arg(long)]
        title: Option<String>,
        #[command(flatten)]
        notes: NotesArgs,
        /// Fill the notes with the commit subjects since the previous tag
        #[arg(long, conflicts_with_all = ["notes", "notes_file"])]
        generate_notes: bool,
        /// Save as a draft, visible only to those who can publish it
        #[arg(long)]
        draft: bool,
        #[arg(long)]
        prerelease: bool,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Change a release's title, notes, draft or prerelease flag
    #[command(
        after_help = "Examples:\n  gq release edit -R team/api v1.3.0 --draft false\n  gq release edit -R team/api v1.3.0 --notes-file CHANGES.md"
    )]
    Edit {
        #[command(flatten)]
        repo: RepoArg,
        tag: String,
        #[arg(long)]
        title: Option<String>,
        #[command(flatten)]
        notes: NotesArgs,
        #[arg(long, value_name = "true|false")]
        draft: Option<bool>,
        #[arg(long, value_name = "true|false")]
        prerelease: Option<bool>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Delete a release and all its assets; the tag stays (asks first; --yes to skip)
    #[command(
        after_help = "Examples:\n  gq release delete -R team/api v1.3.0-rc1 --dry-run\n  gq release delete -R team/api v1.3.0-rc1 --yes"
    )]
    Delete {
        #[command(flatten)]
        repo: RepoArg,
        tag: String,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Upload, download and delete release assets
    #[command(subcommand)]
    Asset(asset::Command),
}

/// `/repos/<uid>/releases/<tag>`, the tag one segment, a `/` in it encoded.
async fn release_url(client: &Client, repo: &RepoArg, tag: &str) -> Result<Url> {
    client.repo_resource(&repo.repo, &["releases", tag]).await
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::List { repo, page } => {
            let url = client.repo_resource(&repo.repo, &["releases"]).await?;
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|release| {
                        vec![
                            output::field(release, "tag"),
                            flags(release),
                            output::field(release, "asset_count"),
                            output::field(release, "created_at"),
                            output::field(release, "title"),
                        ]
                    })
                    .collect();
                output::table(&["TAG", "KIND", "ASSETS", "CREATED", "TITLE"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::View { repo, tag } => {
            let body = client.get(release_url(&client, &repo, &tag).await?).await?;
            ctx.out.show(&body, describe);
        }
        Command::Create {
            repo,
            tag,
            target,
            title,
            notes,
            generate_notes,
            draft,
            prerelease,
            write,
        } => {
            let mut fields = Map::new();
            fields.insert("tag".into(), json!(tag));
            if let Some(target) = target {
                fields.insert("target".into(), json!(target));
            }
            if let Some(title) = title {
                fields.insert("title".into(), json!(title));
            }
            if let Some(notes) = notes.read()? {
                fields.insert("notes".into(), json!(notes));
            }
            for (key, on) in [
                ("generate_notes", generate_notes),
                ("draft", draft),
                ("prerelease", prerelease),
            ] {
                if on {
                    fields.insert(key.into(), json!(true));
                }
            }
            let url = client.repo_resource(&repo.repo, &["releases"]).await?;
            let body = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out.show(&body, |release| {
                let tag_note = match release["tag_created"].as_bool() {
                    Some(true) if write.dry_run => " (with its tag)",
                    Some(true) => " (tag created)",
                    _ => "",
                };
                format!(
                    "{}{tag_note}\n\n{}",
                    outcome(&write, "Created", "Would create"),
                    describe(release)
                )
            });
        }
        Command::Edit {
            repo,
            tag,
            title,
            notes,
            draft,
            prerelease,
            write,
        } => {
            let mut fields = Map::new();
            if let Some(title) = title {
                fields.insert("title".into(), json!(title));
            }
            if let Some(notes) = notes.read()? {
                fields.insert("notes".into(), json!(notes));
            }
            if let Some(draft) = draft {
                fields.insert("draft".into(), json!(draft));
            }
            if let Some(prerelease) = prerelease {
                fields.insert("prerelease".into(), json!(prerelease));
            }
            if fields.is_empty() {
                return Err(Error::usage("nothing to change")
                    .with_hint("pass --title, --notes, --notes-file, --draft or --prerelease"));
            }
            let url = release_url(&client, &repo, &tag).await?;
            let body = client
                .write(Method::PATCH, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out.show(&body, |release| {
                format!(
                    "{}\n\n{}",
                    outcome(&write, "Updated", "Would update"),
                    describe(release)
                )
            });
        }
        Command::Delete {
            repo,
            tag,
            confirm,
            write,
        } => {
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!("Delete release {tag} of {} and all its assets", repo.repo))?;
            }
            let url = release_url(&client, &repo, &tag).await?;
            let body = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out.show(&body, |release| {
                format!(
                    "{} release {}",
                    outcome(&write, "Deleted", "Would delete"),
                    output::field(release, "tag")
                )
            });
        }
        Command::Asset(command) => asset::run(command, ctx, &client).await?,
    }
    Ok(())
}

fn flags(release: &Value) -> String {
    let mut kind = Vec::new();
    if release["draft"].as_bool() == Some(true) {
        kind.push("draft");
    }
    if release["prerelease"].as_bool() == Some(true) {
        kind.push("prerelease");
    }
    if kind.is_empty() {
        "release".to_string()
    } else {
        kind.join(",")
    }
}

fn describe(release: &Value) -> String {
    let mut out = vec![
        format!(
            "{} {} [{}]",
            output::field(release, "tag"),
            output::field(release, "title"),
            flags(release)
        ),
        format!(
            "Created by {} at {}",
            output::field(release, "created_by"),
            output::field(release, "created_at")
        ),
    ];
    let notes = release["notes"].as_str().unwrap_or_default().trim();
    if !notes.is_empty() {
        out.push(String::new());
        out.push(notes.to_string());
    }
    if let Some(assets) = release["assets"].as_array().filter(|a| !a.is_empty()) {
        out.push(String::new());
        let rows: Vec<Vec<String>> = assets
            .iter()
            .map(|asset| {
                vec![
                    output::field(asset, "name"),
                    output::field(asset, "size"),
                    output::field(asset, "sha256"),
                ]
            })
            .collect();
        out.push(output::table(&["ASSET", "SIZE", "SHA256"], &rows));
    }
    out.join("\n")
}
