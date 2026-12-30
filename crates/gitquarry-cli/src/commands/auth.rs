use super::Ctx;
use crate::client::Client;
use crate::config::{self, Place, StoreChoice, Token};
use crate::error::{Error, Result};
use crate::output;
use clap::Subcommand;
use serde_json::{Value, json};
use std::io::{IsTerminal, Read};

/// The longest stdin `login` reads; far above any token.
const MAX_TOKEN_INPUT: u64 = 16 * 1024;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Store an API token for a host; the token is read from stdin, never from an argument
    #[command(after_help = "\
gq can't mint a token itself. Do it on the server's /_account/pat page, where
\"gq (command line)\" fills the form in, or with `gitquarry token create --out FILE`
on the server, then pipe it in. It has to be an API token; a git token is refused.
The token is checked against /_api/v1/whoami before it is stored.

It goes to the system keyring, or to hosts.toml in plain text (mode 0600) when
there is none, as on most servers and in CI; the output says which. Log in again
to move a token from the file to the keyring, or back with --token-store file.
On Windows it goes to Credential Manager only, or login fails.

What to give it (the names of the permissions on that page):
  contents:read, merge_requests:read, issues:read     look at them
  contents:write, merge_requests:write, issues:write  change them, except merging
  merge:write                                         `gq mr merge`
  releases:write                                      publish releases
  settings:write                                      a repo's settings
  repo:create                                         `gq repo create` in your namespace and groups, no repo needed
  tokens:read, groups:read                            `gq token list`, `gq group list`
Name each repo or group it needs, up to what those permissions need there.
Paths are optional: a directory or file of a repo, to reach nothing else.

Examples:
  gq auth login --host https://git.example.com --with-token < token.txt
  printf '%s' \"$TOKEN\" | gq auth login --host git.example.com --with-token")]
    Login {
        /// Read the token from stdin (required: gq never takes a token as an argument)
        #[arg(long)]
        with_token: bool,
        /// Where to keep the token
        #[arg(
            long,
            value_enum,
            default_value = "auto",
            env = "GQ_TOKEN_STORE",
            hide_env_values = true,
            value_name = "STORE"
        )]
        token_store: StoreChoice,
    },
    /// Show the host, the user and the token in use, and where the token came from
    #[command(after_help = "Examples:\n  gq auth status\n  gq auth status --json")]
    Status,
    /// Forget the stored token for a host (the default host unless --host)
    #[command(after_help = "Examples:\n  gq auth logout\n  gq auth logout --host https://git.example.com")]
    Logout,
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    match command {
        Command::Login {
            with_token,
            token_store,
        } => login(with_token, token_store, ctx).await,
        Command::Status => status(ctx).await,
        Command::Logout => logout(ctx),
    }
}

async fn login(with_token: bool, token_store: StoreChoice, ctx: &Ctx) -> Result<()> {
    token_store.check_supported()?;
    if !with_token {
        return Err(Error::usage("gq auth login needs --with-token and the token on stdin")
            .with_hint("gq auth login --host https://git.example.com --with-token < token.txt"));
    }
    if std::io::stdin().is_terminal() {
        return Err(
            Error::usage("--with-token reads the token from stdin, and stdin is a terminal")
                .with_hint("pipe it in so it is never echoed: gq auth login --with-token < token.txt"),
        );
    }
    let host = ctx
        .global
        .host
        .as_deref()
        .ok_or_else(|| Error::usage("no host to log in to").with_hint("pass --host https://… or set GQ_HOST"))?;
    let host = config::normalize_host(host, ctx.global.allow_http)?;
    let mut input = String::new();
    std::io::stdin()
        .take(MAX_TOKEN_INPUT)
        .read_to_string(&mut input)
        .map_err(|e| Error::io(format!("cannot read the token from stdin: {e}")))?;
    let token = input
        .lines()
        .next()
        .and_then(Token::new)
        .ok_or_else(|| Error::usage("no token on stdin"))?;

    let client = Client::with_token(host.clone(), &token, ctx.out)?;
    let whoami = client.get(client.url(&["whoami"])?).await?;
    let user = whoami
        .pointer("/user/username")
        .and_then(Value::as_str)
        .map(str::to_string);
    let stored = config::store(&host, token, user.clone(), token_store)?;
    let body = json!({
        "host": config::host_key(&host),
        "user": user,
        "config_file": stored.path.display().to_string(),
        "token_store": stored.place.as_str(),
        "note": stored.note,
    });
    ctx.out.show(&body, |_| {
        let place = match stored.place {
            Place::Keyring => "the system keyring".to_string(),
            Place::File => stored.path.display().to_string(),
        };
        format!(
            "Logged in to {} as {} (token stored in {place})",
            config::host_key(&host),
            user.as_deref().unwrap_or("?"),
        )
    });
    if let Some(note) = &stored.note {
        ctx.out.note(&format!("note: {note}"));
    }
    if config::env_token_set() {
        ctx.out
            .note("note: GQ_TOKEN is set and takes precedence over the stored token");
    }
    Ok(())
}

async fn status(ctx: &Ctx) -> Result<()> {
    let credentials = config::resolve(ctx.global.host.as_deref(), ctx.global.allow_http)?;
    let client = Client::new(&credentials, ctx.out)?;
    let whoami = client.get(client.url(&["whoami"])?).await?;
    let body = json!({
        "host": config::host_key(&credentials.host),
        "token_source": credentials.source.as_str(),
        "whoami": whoami,
    });
    ctx.out.show(&body, |body| {
        let whoami = &body["whoami"];
        let user = &whoami["user"];
        let token = &whoami["token"];
        let admin = if user["is_admin"].as_bool() == Some(true) {
            " (instance admin)"
        } else {
            ""
        };
        let mut lines = vec![
            format!("Host:    {}", output::field(body, "host")),
            format!("User:    {}{admin}", output::field(user, "username")),
            format!(
                "Token:   {} (from {}), expires {}",
                output::field(token, "label"),
                output::field(body, "token_source"),
                output::field(token, "expires_at")
            ),
            format!("May:     {}", output::permissions(token)),
            format!("Class:   {}", output::field(token, "class")),
        ];
        for (key, label) in [
            ("create_in", "Creates in"),
            ("groups", "Groups"),
            ("packages_in", "Packages in"),
        ] {
            if !token[key].is_null() {
                lines.push(format!("{label}: {}", output::places(token, key)));
            }
        }
        if token["adds_created"].as_bool() == Some(true) {
            lines.push("Adds to itself the repos it makes".to_string());
        }
        let namespaces: Vec<String> = token["namespaces"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|place| {
                // `namespace` is null once it gives the token nothing.
                let name = match &place["namespace"] {
                    Value::Null => format!("{} (gives nothing now)", output::field(place, "uid")),
                    _ => output::field(place, "namespace"),
                };
                format!("  {name}  {}", output::field(place, "ceiling"))
            })
            .collect();
        if !namespaces.is_empty() {
            lines.push("Namespaces:".to_string());
            lines.extend(namespaces);
        }
        let repos: Vec<String> = output::items(&whoami["repos"])
            .iter()
            .map(|repo| {
                format!(
                    "  {}  {}",
                    output::field(repo, "repo"),
                    output::field(repo, "permission")
                )
            })
            .collect();
        if !repos.is_empty() {
            lines.push("Repos:".to_string());
            lines.extend(repos);
        }
        lines.join("\n")
    });
    Ok(())
}

fn logout(ctx: &Ctx) -> Result<()> {
    let host = config::logout_target(ctx.global.host.as_deref(), ctx.global.allow_http)?;
    let removed = config::forget(&host)?;
    let body = json!({ "host": config::host_key(&host), "logged_out": removed });
    ctx.out.show(&body, |_| {
        if removed {
            format!("Logged out of {}", config::host_key(&host))
        } else {
            format!("No token stored for {}", config::host_key(&host))
        }
    });
    if config::env_token_set() {
        ctx.out.note("note: GQ_TOKEN is still set and still applies");
    }
    Ok(())
}
