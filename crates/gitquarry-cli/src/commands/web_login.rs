//! `gq auth login --web`: a token approved in the browser and collected here,
//! without it ever being shown.
//!
//! `gq` keeps a random verifier and sends only its hash. The server answers a
//! code, which goes in the page's URL, and a confirmation, which doesn't: whoever
//! approves has to read it off this terminal. The token is then given once, to
//! whoever has the verifier.

use super::{Ctx, auth};
use crate::cli::WriteArgs;
use crate::client::{Client, RepoName};
use crate::config::{self, StoreChoice, Token};
use crate::error::{Error, Result};
use crate::output;
use clap::{Args, ValueEnum};
use reqwest::{Method, Url};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Bounds on what the server says, so that a broken one neither gets hammered
/// nor keeps `gq` waiting for ever.
const MAX_WAIT: Duration = Duration::from_secs(30 * 60);
const MAX_INTERVAL: Duration = Duration::from_secs(30);
/// Past the server's own deadline: one approved at the last moment is still
/// there for a while.
const COLLECT_GRACE: Duration = Duration::from_secs(150);

/// What the page is filled in with. All of it can be changed there.
#[derive(Debug, Args)]
pub struct Asks {
    /// What the token is for (default: gq)
    #[arg(long = "use", value_enum, value_name = "USE", requires = "web")]
    token_use: Option<TokenUse>,
    /// A repo it is to reach (repeatable)
    #[arg(long = "repo", value_name = "NAMESPACE/NAME", requires = "web")]
    repos: Vec<RepoName>,
    /// A group or personal namespace it is to reach, or to create or publish in (repeatable)
    #[arg(long = "group", value_name = "GROUP", requires = "web")]
    groups: Vec<RepoName>,
    /// Print the page's address and open nothing
    #[arg(long, requires = "web")]
    no_browser: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TokenUse {
    /// Read and change code, merge requests and issues
    Gq,
    /// Only create repos
    Create,
    /// Create repos and work in those it creates
    Agent,
    /// Publish packages
    Packages,
    /// Read code and review merge requests
    Review,
    /// Publish releases
    Release,
}

impl TokenUse {
    /// As the server calls it.
    fn as_str(self) -> &'static str {
        match self {
            TokenUse::Gq => "gq",
            TokenUse::Create => "create",
            TokenUse::Agent => "agent",
            TokenUse::Packages => "packages",
            TokenUse::Review => "review",
            TokenUse::Release => "release",
        }
    }
}

/// A login the server has started.
struct Started {
    code: String,
    confirmation: String,
    expires_in: Duration,
    interval: Duration,
}

pub async fn run(asks: &Asks, token_store: StoreChoice, ctx: &Ctx) -> Result<()> {
    let host = auth::host(ctx)?;
    let client = Client::anonymous(host.clone(), ctx.out)?;
    let verifier = hex(&rand::random::<[u8; 32]>());
    let started = start(&client, asks, &verifier).await?;

    let mut page = client.page(&["_account", "pat", "authorize"])?;
    page.query_pairs_mut().append_pair("code", &started.code);
    // Said whatever `--json` asks for: without it nobody can go on.
    output::note(&format!(
        "Approve this login in a browser, on\n\n  {page}\n\n\
         Check that the page shows the code   {}\n\
         and type there this confirmation     {}\n\n\
         Don't give the confirmation to anybody. Waiting for up to {} minutes...",
        started.code,
        started.confirmation,
        started.expires_in.as_secs().div_ceil(60),
    ));
    if !asks.no_browser && !open(&page) {
        output::note("No browser could be opened here: open the page yourself, on this computer or another.");
    }

    let (token, label) = collect(&client, &started, &verifier).await?;
    let kept = auth::keep(&host, token.clone(), token_store, ctx).await;
    if kept.is_err() {
        give_up(&host, &token, &label, ctx).await;
    }
    kept
}

async fn start(client: &Client, asks: &Asks, verifier: &str) -> Result<Started> {
    let names = |names: &[RepoName]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
    let mut body = json!({
        "challenge": hex(&Sha256::digest(verifier.as_bytes())),
        "use": asks.token_use.unwrap_or(TokenUse::Gq).as_str(),
        "repos": names(&asks.repos),
        "groups": names(&asks.groups),
    });
    if let Some(device) = device() {
        body["device"] = json!(device);
    }
    let answer = client.post_outside_api(&["_login", "gq"], &body).await.map_err(|e| {
        // An older server takes the address for a repo's, and one without its
        // pages has nothing there.
        if e.is_foreign() && !e.is_server_failure() {
            e.with_hint(
                "this server can't log gq in through the browser: it takes GitQuarry 0.9.0 or later with its web UI on. \
                 Use --with-token",
            )
        } else {
            e
        }
    })?;
    let seconds = |key: &str| answer[key].as_u64().map(Duration::from_secs);
    let (Some(code), Some(confirmation), Some(expires_in), Some(interval)) = (
        plain(&answer["code"]),
        plain(&answer["confirmation"]),
        seconds("expires_in"),
        seconds("interval"),
    ) else {
        return Err(Error::invalid_response(
            "the server's answer to the login makes no sense",
        ));
    };
    Ok(Started {
        code,
        confirmation,
        expires_in: expires_in.min(MAX_WAIT),
        interval: interval.clamp(Duration::from_secs(1), MAX_INTERVAL),
    })
}

/// A code the server made, which ends up in a terminal and in the arguments of
/// another program: nothing but letters, digits and dashes.
fn plain(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let valid = (1..=32).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    valid.then(|| text.to_string())
}

/// The token and its label, once somebody approves it.
async fn collect(client: &Client, started: &Started, verifier: &str) -> Result<(Token, String)> {
    let body = json!({ "code": started.code, "verifier": verifier });
    let deadline = Instant::now() + started.expires_in + COLLECT_GRACE;
    let mut lost_answer = false;
    while Instant::now() < deadline {
        tokio::time::sleep(started.interval).await;
        let answer = match client.post_outside_api(&["_login", "gq", "token"], &body).await {
            Ok(answer) => answer,
            Err(e) if e.rate_limit_wait().is_some() => {
                let asked = e.rate_limit_wait().and_then(|wait| wait.parse().ok()).unwrap_or(60);
                tokio::time::sleep(Duration::from_secs(asked).min(Duration::from_secs(60))).await;
                continue;
            }
            // The next one tells whether this one carried the token.
            Err(e) if e.is_answer_lost() || (e.is_foreign() && e.is_server_failure()) => {
                lost_answer = true;
                continue;
            }
            Err(e) if e.is_not_found() => return Err(expired(lost_answer)),
            Err(e) => return Err(e),
        };
        match answer["status"].as_str() {
            Some("pending") => {}
            Some("denied") => {
                return Err(Error::not_logged_in("the login was denied in the browser")
                    .with_hint("run gq auth login --web again if that was a mistake"));
            }
            Some("approved") => {
                let token = answer["token"].as_str().and_then(Token::new);
                let token =
                    token.ok_or_else(|| Error::invalid_response("the server approved the login without a token"))?;
                return Ok((token, output::field(&answer, "label")));
            }
            _ => {
                return Err(Error::invalid_response(
                    "the server's answer to the login makes no sense",
                ));
            }
        }
    }
    Err(expired(lost_answer))
}

fn expired(lost_answer: bool) -> Error {
    let error = Error::not_logged_in("the login expired, or was ended, before gq got a token");
    if lost_answer {
        error.with_hint(
            "some answers of the server were lost: if you approved it, revoke on /_account/pat the token it made, \
             and run gq auth login --web again",
        )
    } else {
        error.with_hint("run gq auth login --web again, and approve it within the time it says")
    }
}

/// Revokes a token that couldn't be kept, which nobody could use or find.
async fn give_up(host: &Url, token: &Token, label: &str, ctx: &Ctx) {
    let write = WriteArgs {
        dry_run: false,
        idempotency_key: None,
    };
    let revoked = async {
        let client = Client::with_token(host.clone(), token, ctx.out)?;
        client
            .write(Method::DELETE, client.url(&["tokens", "self"])?, None, &write)
            .await
    }
    .await;
    match revoked {
        Ok(_) => output::note("The new token couldn't be stored, so gq has revoked it."),
        Err(e) => output::note(&format!(
            "The new token couldn't be stored, nor revoked ({e}): revoke `{}` on {}/_account/pat",
            label.escape_debug(),
            config::host_key(host)
        )),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// What this computer calls itself, for its owner to recognise on the page.
/// `None` for a name the server wouldn't take.
fn device() -> Option<String> {
    #[cfg(unix)]
    let name = rustix::system::uname().nodename().to_str().ok()?.to_string();
    #[cfg(not(unix))]
    let name = std::env::var("COMPUTERNAME").ok()?;
    let valid = (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    valid.then_some(name)
}

/// Whether a browser was asked to open `page`. Not where there is no screen,
/// or only somebody else's: over SSH it would open on the other computer.
fn open(page: &Url) -> bool {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let screen = if cfg!(any(windows, target_os = "macos")) {
        !set("SSH_CONNECTION")
    } else {
        set("DISPLAY") || set("WAYLAND_DISPLAY")
    };
    if !screen {
        return false;
    }
    // Never through a shell. The page is this host's, with a code `plain` let by.
    let mut command = if cfg!(windows) {
        let mut command = Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    command
        .arg(page.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}
