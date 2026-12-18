use crate::cli::{ConfirmArgs, RepoArg, WriteArgs};
use crate::client::Client;
use crate::commands::Ctx;
use crate::error::{Error, Result};
use crate::output;
use clap::Subcommand;
use reqwest::{Method, Url};
use serde_json::json;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Upload a file as an asset of a release (streamed, never read whole)
    #[command(
        after_help = "Examples:\n  gq release asset upload -R team/api v1.3.0 dist/api-linux-amd64.tar.gz\n  gq release asset upload -R team/api v1.3.0 build/out.bin --name api.bin"
    )]
    Upload {
        #[command(flatten)]
        repo: RepoArg,
        tag: String,
        /// The file to upload
        file: PathBuf,
        /// The asset's name (default: the file's name)
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Download an asset to a file, or to stdout with -o -
    #[command(after_help = "\
With -o -, the asset's bytes are the whole of stdout, so --json prints nothing more.

Examples:
  gq release asset download -R team/api v1.3.0 api.tar.gz
  gq release asset download -R team/api v1.3.0 api.tar.gz -o - | tar xz")]
    Download {
        #[command(flatten)]
        repo: RepoArg,
        tag: String,
        name: String,
        /// Where to write it: a path, or - for stdout (default: the asset's name, here)
        #[arg(short, long, value_name = "FILE")]
        output: Option<String>,
        /// Overwrite the output file if it exists
        #[arg(long)]
        clobber: bool,
    },
    /// Delete an asset (asks first; --yes to skip)
    #[command(after_help = "Examples:\n  gq release asset delete -R team/api v1.3.0 api.tar.gz --yes")]
    Delete {
        #[command(flatten)]
        repo: RepoArg,
        tag: String,
        name: String,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
}

fn asset_url(client: &Client, op: &str, repo: &RepoArg, tag: &str, name: &str) -> Result<Url> {
    let mut url = client.repo_url(&["releases", "assets", op], &repo.repo)?;
    url.query_pairs_mut().append_pair("tag", tag).append_pair("name", name);
    Ok(url)
}

pub async fn run(command: Command, ctx: &Ctx, client: &Client) -> Result<()> {
    match command {
        Command::Upload {
            repo,
            tag,
            file,
            name,
            write,
        } => {
            let name = match name {
                Some(name) => name,
                None => file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
                    .ok_or_else(|| Error::usage("the file has no usable name; pass --name"))?,
            };
            let opened = tokio::fs::File::open(&file)
                .await
                .map_err(|e| Error::io(format!("cannot open {}: {e}", file.display())))?;
            let len = opened
                .metadata()
                .await
                .map_err(|e| Error::io(format!("cannot stat {}: {e}", file.display())))?
                .len();
            let url = asset_url(client, "upload", &repo, &tag, &name)?;
            let body = client.upload(url, opened, len, &write).await?;
            ctx.out.show(&body, |asset| {
                let prefix = if write.dry_run { "Would upload" } else { "Uploaded" };
                format!(
                    "{prefix} {} ({} bytes) to {tag}",
                    output::field(asset, "name"),
                    if write.dry_run {
                        len.to_string()
                    } else {
                        output::field(asset, "size")
                    }
                )
            });
        }
        Command::Download {
            repo,
            tag,
            name,
            output: target,
            clobber,
        } => {
            let target = target.unwrap_or_else(|| name.clone());
            let url = asset_url(client, "download", &repo, &tag, &name)?;
            if target == "-" {
                let mut response = client.download(url).await?;
                let mut stdout = tokio::io::stdout();
                while let Some(chunk) = response.chunk().await.map_err(broke_off)? {
                    stdout.write_all(&chunk).await?;
                }
                stdout.flush().await?;
                return Ok(());
            }
            let path = PathBuf::from(&target);
            if !clobber && tokio::fs::try_exists(&path).await? {
                return Err(Error::usage(format!("{} already exists", path.display()))
                    .with_hint("pass --clobber to overwrite it, or -o another path"));
            }
            let response = client.download(url).await?;
            let bytes = save(response, &path).await?;
            let body = json!({ "name": name, "path": path.display().to_string(), "bytes": bytes });
            ctx.out.show(&body, |_| {
                format!("Downloaded {name} ({bytes} bytes) to {}", path.display())
            });
        }
        Command::Delete {
            repo,
            tag,
            name,
            confirm,
            write,
        } => {
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!("Delete asset {name} of release {tag} of {}", repo.repo))?;
            }
            let url = asset_url(client, "delete", &repo, &tag, &name)?;
            let body = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out.show(&body, |asset| {
                let prefix = if write.dry_run { "Would delete" } else { "Deleted" };
                format!("{prefix} asset {} of {tag}", output::field(asset, "name"))
            });
        }
    }
    Ok(())
}

fn broke_off(e: reqwest::Error) -> Error {
    Error::network(format!("the download broke off: {e}"))
}

/// Streams the body into a sibling of `path`, renamed over it only once
/// complete, so a broken download never leaves a partial file under the
/// asset's name.
async fn save(mut response: reqwest::Response, path: &Path) -> Result<u64> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::usage(format!("{} is not a file path", path.display())))?;
    let partial = dir.join(format!(".{file_name}.gq-part-{}", std::process::id()));
    let written = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
            .await
            .map_err(|e| Error::io(format!("cannot create {}: {e}", partial.display())))?;
        let mut bytes = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(broke_off)? {
            file.write_all(&chunk).await?;
            bytes += chunk.len() as u64;
        }
        file.sync_all().await?;
        tokio::fs::rename(&partial, path)
            .await
            .map_err(|e| Error::io(format!("cannot move the download to {}: {e}", path.display())))?;
        Ok(bytes)
    }
    .await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&partial).await;
    }
    written
}
