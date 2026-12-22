//! `gitquarry healthcheck [--url URL] [--timeout SECS]`: one `GET /_readyz`
//! for a container runtime's health probe, which runs a command inside the
//! container and reads only its exit status
//! ([Dockerfile `HEALTHCHECK`](https://docs.docker.com/reference/dockerfile/#healthcheck):
//! 0 healthy, 1 unhealthy). The image ships no curl, and the probe must not
//! need the bucket or the passphrase, so this speaks HTTP and nothing else.
//!
//! Exits 0 on a 200 and 1 on anything else, bad arguments included, since
//! Docker reserves 2. Writes one line to stderr that never repeats the URL
//! (it may carry credentials) nor any error text that could.

use std::process::ExitCode;
use std::time::Duration;

/// The web port the image's `CMD` binds. The real bind can't be looked up
/// without the bucket: it is `--web-bind`, or `web_bind` in the bucket's
/// `.conf/global.json`, never `gitquarry.toml`. Anything else takes `--url`.
const DEFAULT_URL: &str = "http://127.0.0.1:8080/_readyz";
const DEFAULT_TIMEOUT_SECS: u64 = 5;
const MAX_TIMEOUT_SECS: u64 = 300;
/// Longest reason code worth echoing; `/_readyz` sends far shorter ones.
const MAX_REASON_LEN: usize = 40;

const USAGE: &str = "\
usage: gitquarry healthcheck [--url http://127.0.0.1:8080/_readyz] [--timeout 5]

GETs /_readyz and exits 0 when it answers 200, 1 otherwise (not ready,
no answer, bad arguments). For a container HEALTHCHECK; needs neither the
bucket nor the passphrase. --timeout is in seconds, 1 to 300.";

struct Args {
    url: reqwest::Url,
    timeout: Duration,
}

pub async fn run(rest: &[String]) -> ExitCode {
    let args = match parse_args(rest) {
        Ok(Some(args)) => args,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => return fail(&message),
    };
    let client = match reqwest::Client::builder()
        .timeout(args.timeout)
        // A redirect means something other than gitquarry answered.
        .redirect(reqwest::redirect::Policy::none())
        // Docker can put its proxy settings in every container's environment;
        // the proxy would answer for its own loopback, not this container's.
        .no_proxy()
        .build()
    {
        Ok(client) => client,
        // Only a TLS backend failing to load gets here; nothing to add.
        Err(_) => return fail("couldn't build the HTTP client"),
    };
    let mut response = match client.get(args.url).send().await {
        Ok(response) => response,
        Err(e) if e.is_timeout() => {
            return fail(&format!("no answer within {} s", args.timeout.as_secs()));
        }
        Err(e) if e.is_connect() => return fail("connection failed"),
        // Only the kind of failure is reported: reqwest's own text names
        // the URL.
        Err(_) => return fail("request failed"),
    };
    let status = response.status();
    if status == reqwest::StatusCode::OK {
        say("ready");
        return ExitCode::SUCCESS;
    }
    let first_chunk = response.chunk().await.ok().flatten().unwrap_or_default();
    match reason_code(&first_chunk) {
        Some(reason) => fail(&format!("not ready ({}: {reason})", status.as_u16())),
        None => fail(&format!("not ready (HTTP {})", status.as_u16())),
    }
}

fn parse_args(rest: &[String]) -> Result<Option<Args>, String> {
    let mut url = None;
    let mut timeout = Duration::from_secs(DEFAULT_TIMEOUT_SECS);
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--url" => {
                let value = it.next().ok_or("--url needs a value")?;
                url = Some(parse_url(value)?);
            }
            "--timeout" => {
                let value = it.next().ok_or("--timeout needs a value")?;
                timeout = parse_timeout(value)?;
            }
            "--help" | "-h" => {
                // stdout, not tracing, because --help output is the CLI's answer
                println!("{USAGE}");
                return Ok(None);
            }
            // The argument itself isn't echoed: it may be a URL with
            // credentials passed without --url.
            _ => return Err("unexpected argument (see --help)".to_string()),
        }
    }
    let url = match url {
        Some(url) => url,
        None => parse_url(DEFAULT_URL)?,
    };
    Ok(Some(Args { url, timeout }))
}

fn parse_url(value: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(value).map_err(|_| "--url is not a valid URL".to_string())?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        _ => Err("--url must be http:// or https://".to_string()),
    }
}

fn parse_timeout(value: &str) -> Result<Duration, String> {
    match value.trim().parse::<u64>() {
        Ok(secs) if (1..=MAX_TIMEOUT_SECS).contains(&secs) => Ok(Duration::from_secs(secs)),
        _ => Err(format!("--timeout must be whole seconds, 1 to {MAX_TIMEOUT_SECS}")),
    }
}

/// The code after `not ready: ` in a `/_readyz` body, only when it has the
/// shape `/_readyz` gives it, so a body from something else is never echoed.
fn reason_code(body: &[u8]) -> Option<&str> {
    let reason = std::str::from_utf8(body).ok()?.strip_prefix("not ready: ")?.trim_end();
    let well_formed = !reason.is_empty()
        && reason.len() <= MAX_REASON_LEN
        && reason
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b':');
    well_formed.then_some(reason)
}

fn fail(message: &str) -> ExitCode {
    say(message);
    ExitCode::FAILURE
}

fn say(message: &str) {
    // stderr, not tracing: this one line is the command's answer, read by
    // `docker inspect` from the health log.
    eprintln!("healthcheck: {message}");
}
