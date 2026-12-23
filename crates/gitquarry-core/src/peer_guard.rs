//! The gate in front of every connection core opens to a linked peer's own
//! URL: the `git fetch` behind [`crate::app::AppContext::open_remote_mirror_at`]
//! and the web UI's live PR tab. Those URLs reach core from federation, which
//! took them from the peer itself or from gossip, so they are attacker-chosen
//! and must not point this server at its own internal network. Same rule as
//! `gitquarry_federation::instance_client` applies to its peer calls, same
//! address list ([`gitquarry_wire::address::classify`]), same lab opt-in.

use anyhow::{Context, Result, bail};
use gitquarry_wire::address::{classify, shown_url};
use std::ffi::{OsStr, OsString};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);

/// `ssh://` has no port in the `url` crate's table of defaults.
const SSH_DEFAULT_PORT: u16 = 22;

/// The ssh git runs against an `ssh://` peer. A prompt has nobody to answer
/// it, and ssh asking for one from its own process group is stopped by the
/// terminal until the timeout. The rest gives up, after a minute, on a peer
/// that never finishes connecting or whose host went away: git's
/// `http.lowSpeedLimit` has no ssh counterpart. A peer whose sshd still
/// answers but sends no data is left to `git::peer_watch`.
const PEER_SSH: &str = "ssh -o BatchMode=yes -o ConnectTimeout=60 -o ServerAliveInterval=15 -o ServerAliveCountMax=4";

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
/// under [`PeerTransport::AllowInsecure`]), credentials in the URL, a host
/// or ssh user that isn't a plain name, a host that doesn't resolve in
/// time, or, under [`PeerTransport::SecureOnly`], any internal address.
pub async fn check(url: &str, transport: PeerTransport) -> Result<CheckedPeerUrl> {
    let shown = shown_url(url);
    let parsed = reqwest::Url::parse(url).with_context(|| format!("invalid peer URL {shown}"))?;
    let scheme = parsed.scheme();
    match (scheme, transport) {
        ("https" | "ssh", _) | ("http", PeerTransport::AllowInsecure) => {}
        ("http", PeerTransport::SecureOnly) => bail!(
            "peer uses http:// and insecure peers are not allowed: {shown} (set allow_insecure_peers = true under \
             [federation] in gitquarry.toml for a lab)"
        ),
        (other, _) => bail!("peer URL {shown} uses {other}://, not https:// or ssh://"),
    }
    require_plain_address(&parsed)?;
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
    if scheme == "ssh" {
        git_args.push(OsString::from("-c"));
        git_args.push(OsString::from(format!("core.sshCommand={PEER_SSH}")));
    }
    if transport == PeerTransport::AllowInsecure {
        return Ok(CheckedPeerUrl {
            url: url.to_string(),
            git_args,
            pin: None,
        });
    }

    let host = parsed
        .host_str()
        .with_context(|| format!("peer URL {shown} has no host"))?;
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
        bail!("{shown} resolves to no address");
    }
    if let Some((ip, class)) = addrs
        .iter()
        .find_map(|addr| classify(addr.ip()).map(|class| (addr.ip(), class)))
    {
        bail!(
            "refusing to reach peer {shown}: it resolves to {ip}, a {class} address (set allow_insecure_peers = true \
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
    if scheme == "ssh" {
        let host = host.to_string();
        return pin_ssh(parsed, host, port, addrs, git_args);
    }
    // curl takes these instead of resolving the name again, so a DNS answer
    // that changes between this check and git's connection (rebinding) is
    // never used. git before 2.37 ignores the key and resolves on its own.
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
    Ok(CheckedPeerUrl {
        url: url.to_string(),
        git_args,
        pin: Some((host.to_string(), addrs)),
    })
}

/// ssh resolves the name itself and has no option to take an address from
/// git, so the URL is rewritten to the first checked address instead, and
/// `HostKeyAlias` keeps the host key looked up and recorded under the name,
/// in the `[host]:port` form ssh itself uses off port 22 (the alias replaces
/// that whole key, port included). git takes the last `core.sshCommand` it is
/// given, so this one replaces the plain one of [`check`]. `host` passed
/// [`require_plain_address`], so it can't break out of the quotes.
fn pin_ssh(
    mut parsed: reqwest::Url,
    host: String,
    port: u16,
    addrs: Vec<SocketAddr>,
    mut git_args: Vec<OsString>,
) -> Result<CheckedPeerUrl> {
    if parsed.set_ip_host(addrs[0].ip()).is_err() {
        bail!("couldn't pin peer URL {parsed} to its address");
    }
    let alias = if port == SSH_DEFAULT_PORT {
        host.clone()
    } else {
        format!("[{host}]:{port}")
    };
    git_args.push(OsString::from("-c"));
    git_args.push(OsString::from(format!(
        "core.sshCommand={PEER_SSH} -o 'HostKeyAlias={alias}'"
    )));
    Ok(CheckedPeerUrl {
        url: parsed.to_string(),
        git_args,
        pin: Some((host, addrs)),
    })
}

/// A peer URL names a host and, for ssh, the account to log in as; nothing
/// else. A password in it would go to whoever it names and show up in every
/// error and log line that prints the URL. The host and the ssh user end up
/// on ssh's command line, and the host in [`pin_ssh`]'s shell string, so
/// both are held to DNS-name characters and may not start with `-`, which
/// ssh reads as an option (git itself refuses that only since 2.17).
fn require_plain_address(parsed: &reqwest::Url) -> Result<()> {
    if parsed.password().is_some() || (!parsed.username().is_empty() && parsed.scheme() != "ssh") {
        bail!("refusing a peer URL with credentials in it: a peer URL names a host only");
    }
    let plain = |s: &str| {
        !s.is_empty()
            && !s.starts_with('-')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    };
    let host = parsed.host_str().unwrap_or_default();
    let host_ok = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => v6.parse::<std::net::Ipv6Addr>().is_ok(),
        None => plain(host),
    };
    let user = parsed.username();
    if !host_ok || !(user.is_empty() || plain(user)) {
        bail!("refusing peer URL {parsed}: its host or user is not a plain name");
    }
    Ok(())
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
