use super::{Ctx, read_text};
use crate::cli::WriteArgs;
use crate::error::{Error, Result};
use crate::output;
use reqwest::{Method, Url};
use serde_json::{Map, Value};

#[derive(Debug, clap::Args)]
#[command(
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true,
    after_help = "\
PATH is relative to /_api/v1 (a leading /_api/v1 is accepted too) and may carry its own
?query. Fields go into the query string for GET, HEAD and DELETE, and into a JSON object
body otherwise. A write gets a fresh Idempotency-Key unless --idempotency-key is given.
The answer is printed as the server sent it; a failure prints {\"error\": {...}} and exits
with the code its HTTP status maps to (see gq --help). A repo is addressed by its uid,
which `repos -f full_name=` looks up. PATH is sent as written: a `/` inside one segment,
such as in the tag v1/rc1, is written %2F.

What there is to call: `gq api GET /` lists every resource with its URL template and
methods, and `gq api spec` prints the OpenAPI 3.1 document that describes each endpoint's
parameters, bodies, answers, scopes and error codes.

Examples:
  gq api spec > gitquarry-openapi.json
  gq api GET /
  gq api GET /whoami
  gq api GET repos -f full_name=team/api
  gq api GET repos/<uid>/blob -f path=README.md -f start=1 -f end=20
  gq api PATCH repos/<uid> -F archived=true
  gq api POST repos/<uid>/merges/12/comments --input comment.json
  gq api DELETE repos/<uid>/releases/v1%2Frc1 --dry-run
  gq api POST tokens/self/repos --input repos.json"
)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// GET, POST, PATCH, DELETE, ...
    #[arg(required = true)]
    method: Option<String>,
    /// Endpoint path under /_api/v1, such as /whoami or repos/<uid>/tree; / is the index
    #[arg(required = true)]
    path: Option<String>,
    /// A field with a typed value: true, false, null and integers are JSON, the rest strings
    #[arg(short = 'F', long = "field", value_name = "KEY=VALUE")]
    fields: Vec<String>,
    /// A field whose value is always a string
    #[arg(short = 'f', long = "raw-field", value_name = "KEY=VALUE")]
    raw_fields: Vec<String>,
    /// Send this file (or - for stdin) as the request body, as is
    #[arg(long, value_name = "FILE", conflicts_with_all = ["fields", "raw_fields"])]
    input: Option<String>,
    #[command(flatten)]
    write: WriteArgs,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Print the server's OpenAPI document (GET /_api/v1/openapi.json), always JSON
    Spec,
}

pub async fn run(args: Args, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    if let Some(Command::Spec) = args.command {
        let answer = client
            .raw(Method::GET, client.url(&["openapi.json"])?, None, None)
            .await?;
        return print(&answer);
    }
    let (Some(method), Some(path)) = (&args.method, &args.path) else {
        return Err(Error::usage("`gq api` takes METHOD and PATH, or `spec`"));
    };
    let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes())
        .map_err(|_| Error::usage(format!("`{method}` is not an HTTP method")))?;
    let mut url = endpoint(&client.url(&[])?, path)?;

    let mut fields = Map::new();
    for raw in &args.fields {
        let (key, value) = split_field(raw)?;
        fields.insert(key.to_string(), typed(value));
    }
    for raw in &args.raw_fields {
        let (key, value) = split_field(raw)?;
        fields.insert(key.to_string(), Value::from(value));
    }
    let in_query = matches!(method, Method::GET | Method::HEAD | Method::DELETE);
    let mut body = None;
    if in_query && !fields.is_empty() {
        let mut query = url.query_pairs_mut();
        for (key, value) in &fields {
            match value {
                Value::String(s) => query.append_pair(key, s),
                other => query.append_pair(key, &other.to_string()),
            };
        }
    } else if !in_query && !fields.is_empty() {
        body = Some(Value::Object(fields).to_string().into_bytes());
    }
    if let Some(input) = &args.input {
        body = Some(read_text(input)?.into_bytes());
    }
    let writes = !matches!(method, Method::GET | Method::HEAD);
    if writes && args.write.dry_run {
        url.query_pairs_mut().append_pair("dry_run", "true");
    }
    let key = writes.then(|| {
        args.write
            .idempotency_key
            .unwrap_or_else(|| format!("gq-{:032x}", rand::random::<u128>()))
    });
    let answer = client.raw(method, url, body, key).await?;
    print(&answer)
}

/// `answer` as the server sent it, ending in a newline.
fn print(answer: &[u8]) -> Result<()> {
    output::raw(answer)?;
    if !answer.is_empty() && !answer.ends_with(b"\n") {
        output::raw(b"\n")?;
    }
    Ok(())
}

/// `path` resolved under `root` (`<host>/_api/v1`), refused if it resolves
/// outside it (`../`, another host), so the token only ever goes to the API.
fn endpoint(root: &Url, path: &str) -> Result<Url> {
    let (path, query) = match path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (path, None),
    };
    let relative = path.trim_start_matches('/');
    let relative = relative
        .strip_prefix("_api/v1/")
        .or_else(|| (relative == "_api/v1").then_some(""))
        .unwrap_or(relative);
    let mut url = root.clone();
    // The index is the root itself: `/_api/v1/` is no endpoint.
    if !relative.is_empty() {
        url.set_path(&format!("{}/{relative}", root.path()));
    }
    url.set_query(query);
    let inside = url.path() == root.path() || url.path().starts_with(&format!("{}/", root.path()));
    if !inside || url.origin() != root.origin() {
        return Err(Error::usage(format!("`{path}` is not a path under /_api/v1")));
    }
    Ok(url)
}

fn split_field(raw: &str) -> Result<(&str, &str)> {
    raw.split_once('=')
        .filter(|(key, _)| !key.is_empty())
        .ok_or_else(|| Error::usage(format!("`{raw}` is not KEY=VALUE")))
}

fn typed(value: &str) -> Value {
    match value {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "null" => Value::Null,
        _ => value.parse::<i64>().map_or_else(|_| Value::from(value), Value::from),
    }
}
