//! The gate in front of every connection core opens to a linked peer's own
//! URL: the `git fetch` behind [`crate::app::AppContext::open_remote_mirror_at`]
//! and the web UI's live PR tab. Those URLs reach core from federation, which
//! took them from the peer itself or from gossip, so they are attacker-chosen
//! and must not point this server at its own internal network. Same rule as
//! `gitquarry_federation::instance_client` applies to its peer calls, same
//! address list ([`gitquarry_wire::address::classify`]), same lab opt-in.

use anyhow::{Context, Result, bail};
use gitquarry_wire::address::classify;
use std::ffi::{OsStr, OsString};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);

/// `ssh://` has no port in the `url` crate's table of defaults.
const SSH_DEFAULT_PORT: u16 = 22;

/// Whether core may reach a peer over `http://` and at internal addresses:
/// `allow_insecure_peers` under `[federation]` in `gitquarry.toml`, the
/// counterpart of the key of the same name in `gitquarry-federation.toml`.
/// Absent, or with no `[federation]` at all, it is [`Self::SecureOnly`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerTransport {
    /// `https://`, plus `ssh://` for a git URL, and only to public addresses.
    SecureOnly,
    /// `http://` and internal addresses as well, for a lab whose peers live on
    /// loopback or a private network.
    AllowInsecure,
}

/// A peer URL [`check`] accepted. Every connection to it must go through
/// [`Self::git_args`] or [`Self::pin`], which carry what the check decided:
/// no redirects, and under [`PeerTransport::SecureOnly`] the addresses that
/// were checked rather than whatever the name resolves to by then.
#[derive(Debug)]
pub struct CheckedPeerUrl {
    url: String,
    git_args: Vec<OsString>,
    pin: Option<(String, Vec<SocketAddr>)>,
}

/// Parses `url` and, under [`PeerTransport::SecureOnly`], resolves its host
/// and refuses it unless every address is public.
///
/// # Errors
///
/// An unparsable URL, a scheme other than `https://`/`ssh://` (or `http://`
/// under [`PeerTransport::AllowInsecure`]), a host that doesn't resolve in
/// time, or, under [`PeerTransport::SecureOnly`], any internal address.
pub async fn check(url: &str, transport: PeerTransport) -> Result<CheckedPeerUrl> {
    let parsed = reqwest::Url::parse(url).with_context(|| format!("invalid peer URL {url}"))?;
    let scheme = parsed.scheme();
    match (scheme, transport) {
        ("https" | "ssh", _) | ("http", PeerTransport::AllowInsecure) => {}
        ("http", PeerTransport::SecureOnly) => bail!(
            "peer uses http:// and insecure peers are not allowed: {url} (set allow_insecure_peers = true under \
             [federation] in gitquarry.toml for a lab)"
        ),
        (other, _) => bail!("peer URL {url} uses {other}://, not https:// or ssh://"),
    }
    // Only the URL's own scheme: a peer URL is never a reason for git to run
    // another transport (`ext::`, `file://`) through a helper or submodule.
    let mut git_args: Vec<OsString> = [
        "protocol.allow=never".to_string(),
        format!("protocol.{scheme}.allow=always"),
        "http.followRedirects=false".to_string(),
    ]
    .into_iter()
    .flat_map(|value| [OsString::from("-c"), OsString::from(value)])
    .collect();
    if transport == PeerTransport::AllowInsecure {
        return Ok(CheckedPeerUrl {
            url: url.to_string(),
            git_args,
            pin: None,
        });
    }

    let host = parsed
        .host_str()
        .with_context(|| format!("peer URL {url} has no host"))?;
    let port = parsed.port_or_known_default().unwrap_or(SSH_DEFAULT_PORT);
    let literal = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .ok();
    let addrs: Vec<SocketAddr> = match literal {
        Some(ip) => vec![SocketAddr::new(ip, port)],
        None => tokio::time::timeout(RESOLVE_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .with_context(|| format!("resolving {host} timed out"))?
            .with_context(|| format!("couldn't resolve {host}"))?
            .collect(),
    };
    if addrs.is_empty() {
        bail!("{url} resolves to no address");
    }
    if let Some((ip, class)) = addrs
        .iter()
        .find_map(|addr| classify(addr.ip()).map(|class| (addr.ip(), class)))
    {
        bail!(
            "refusing to reach peer {url}: it resolves to {ip}, a {class} address (set allow_insecure_peers = true \
             under [federation] in gitquarry.toml for a lab whose peers are internal)"
        );
    }
    if literal.is_some() {
        return Ok(CheckedPeerUrl {
            url: url.to_string(),
            git_args,
            pin: None,
        });
    }
    // curl takes these instead of resolving the name again, so a DNS answer
    // that changes between this check and git's connection (rebinding) is
    // never used. git before 2.37 ignores the key and resolves on its own.
    // An `ssh://` URL can't be pinned this way: ssh resolves the name itself,
    // so for it the window between this lookup and ssh's stays open.
    if scheme != "ssh" {
        let mut list = String::new();
        for addr in &addrs {
            if !list.is_empty() {
                list.push(',');
            }
            match addr.ip() {
                IpAddr::V4(v4) => list.push_str(&v4.to_string()),
                IpAddr::V6(v6) => list.push_str(&format!("[{v6}]")),
            }
        }
        git_args.push(OsString::from("-c"));
        git_args.push(OsString::from(format!("http.curloptResolve={host}:{port}:{list}")));
    }
    Ok(CheckedPeerUrl {
        url: url.to_string(),
        git_args,
        pin: Some((host.to_string(), addrs)),
    })
}

impl CheckedPeerUrl {
    pub fn url(&self) -> &str {
        &self.url
    }

    /// `-c` options to put before the subcommand of every git run against
    /// [`Self::url`].
    pub fn git_args(&self) -> impl Iterator<Item = &OsStr> {
        self.git_args.iter().map(OsString::as_os_str)
    }

    /// `builder` restricted to the addresses [`check`] accepted. The caller
    /// still has to turn redirects and proxies off: a `Location` is an
    /// address nobody checked, and a proxy resolves the name again itself.
    pub fn pin(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        match &self.pin {
            Some((host, addrs)) => builder.resolve_to_addrs(host, addrs),
            None => builder,
        }
    }
}
