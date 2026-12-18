//! `gq code commit`: one commit of local files to a branch, through
//! `POST /repos/<uid>/commits`.

use crate::cli::{RepoArg, WriteArgs};
use crate::client::Client;
use crate::error::{Error, Result};
use crate::output::{self, Output};
use clap::Args;
use reqwest::Method;
use serde_json::{Map, Value, json};

/// Most bytes of one file the server takes; checked here first so a large
/// file is refused before it is read whole.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Args)]
pub struct CommitArgs {
    #[command(flatten)]
    repo: RepoArg,
    /// The branch to commit to; never the default or a protected one
    #[arg(long)]
    branch: String,
    /// The branch's head you based the change on (default: its head now);
    /// with --create-branch, the commit to start it at (default: the
    /// default branch's head)
    #[arg(long, value_name = "SHA")]
    base: Option<String>,
    /// Make --branch, which must not exist yet
    #[arg(long)]
    create_branch: bool,
    /// The commit message
    #[arg(short, long)]
    message: String,
    /// Write the local FILE at PATH in the repo (- reads stdin)
    #[arg(long, value_name = "PATH=FILE")]
    put: Vec<String>,
    /// Delete PATH
    #[arg(long, value_name = "PATH")]
    delete: Vec<String>,
    /// Move the file at FROM to TO
    #[arg(long = "move", value_name = "FROM=TO")]
    moves: Vec<String>,
    #[command(flatten)]
    write: WriteArgs,
}

fn pair<'a>(flag: &str, raw: &'a str) -> Result<(&'a str, &'a str)> {
    raw.split_once('=')
        .filter(|(left, right)| !left.is_empty() && !right.is_empty())
        .ok_or_else(|| Error::usage(format!("--{flag} takes A=B, got `{raw}`")))
}

/// Standard base64 with padding, for a file that isn't UTF-8.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn read_file(file: &str) -> Result<Vec<u8>> {
    if file == "-" {
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut bytes)
            .map_err(|e| Error::io(format!("cannot read stdin: {e}")))?;
        return Ok(bytes);
    }
    let len = std::fs::metadata(file)
        .map_err(|e| Error::io(format!("cannot read {file}: {e}")))?
        .len();
    if len > MAX_FILE_BYTES {
        return Err(Error::usage(format!(
            "{file} is {len} bytes; a commit takes at most {MAX_FILE_BYTES} per file"
        ))
        .with_hint("push a file this large with git instead"));
    }
    std::fs::read(file).map_err(|e| Error::io(format!("cannot read {file}: {e}")))
}

fn put(path: &str, file: &str) -> Result<Value> {
    let bytes = read_file(file)?;
    Ok(match String::from_utf8(bytes) {
        Ok(text) => json!({ "op": "put", "path": path, "content": text }),
        Err(e) => json!({ "op": "put", "path": path, "content_base64": base64(e.as_bytes()) }),
    })
}

/// The head of `branch`, or of the default branch for `None`.
async fn head(client: &Client, repo: &RepoArg, branch: Option<&str>) -> Result<String> {
    let mut url = client.repo_resource(&repo.repo, &["commits"]).await?;
    url.query_pairs_mut().append_pair("limit", "1");
    if let Some(branch) = branch {
        url.query_pairs_mut().append_pair("rev", branch);
    }
    let page = client.get(url).await?;
    page["revision"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| Error::invalid_response("the commits listing answered no revision"))
}

pub async fn run(args: CommitArgs, client: &Client, out: Output) -> Result<()> {
    let mut changes = Vec::with_capacity(args.put.len() + args.delete.len() + args.moves.len());
    for raw in &args.put {
        let (path, file) = pair("put", raw)?;
        changes.push(put(path, file)?);
    }
    for raw in &args.moves {
        let (from, to) = pair("move", raw)?;
        changes.push(json!({ "op": "move", "from": from, "path": to }));
    }
    changes.extend(args.delete.iter().map(|path| json!({ "op": "delete", "path": path })));
    if changes.is_empty() {
        return Err(Error::usage("nothing to commit").with_hint("pass --put, --delete or --move"));
    }
    let base = match args.base {
        Some(base) => base,
        None if args.create_branch => head(client, &args.repo, None).await?,
        None => head(client, &args.repo, Some(&args.branch)).await?,
    };
    let mut fields = Map::new();
    fields.insert("branch".into(), json!(args.branch));
    fields.insert("base_sha".into(), json!(base));
    fields.insert("message".into(), json!(args.message));
    if args.create_branch {
        fields.insert("create_branch".into(), json!(true));
    }
    fields.insert("changes".into(), Value::Array(changes));
    let url = client.repo_resource(&args.repo.repo, &["commits"]).await?;
    let answer = client
        .write(Method::POST, url, Some(&Value::Object(fields)), &args.write)
        .await?;
    out.show(&answer, |commit| {
        let count = commit["changes"].as_array().map_or(0, Vec::len);
        if args.write.dry_run {
            format!(
                "Dry run, nothing changed. Would commit {count} change(s) to {} on {}, tree {}",
                output::field(commit, "branch"),
                output::short(commit["parent"].as_str().unwrap_or_default()),
                output::short(commit["tree"].as_str().unwrap_or_default())
            )
        } else {
            format!(
                "Committed {} to {} ({count} change(s))",
                output::field(commit, "sha"),
                output::field(commit, "branch")
            )
        }
    });
    Ok(())
}
