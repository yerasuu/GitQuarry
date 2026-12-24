//! Hand-rolled, dependency-free validation for the handful of free-text
//! fields this crate stores — same charset-and-prefix style as
//! `gitquarry-core`'s own `validate.rs` (not shared: this crate never links
//! against core, by design — see the workspace split doc).

use crate::user_error::UserError;
use anyhow::{Result, bail};
use gitquarry_i18n::web::federation_peers as t;
use gitquarry_wire::address::shown_url;

const MAX_INSTANCE_URL_LEN: usize = 512;

/// Core's own cap on a repo path (`gitquarry_core::validate`).
const MAX_REPO_NAME_LEN: usize = 512;

/// A ban reason is public (`/_api/banned-peers`) and travels to every sister,
/// which clamps what it receives to this: a local ban is held to the same
/// bound, so what this instance sends is what the sisters keep.
pub const MAX_BAN_REASON_CHARS: usize = 500;

/// `banned_by` is a username where it was issued; a sister's is cut to this.
pub const MAX_BANNED_BY_CHARS: usize = 64;

/// A local ban's reason, trimmed: what [`clamp_ban_text`] would leave as it is.
///
/// # Errors
///
/// Empty, longer than [`MAX_BAN_REASON_CHARS`], or with control characters.
pub fn validate_ban_reason(reason: &str) -> Result<()> {
    let reason = reason.trim();
    if reason.is_empty() {
        bail!(UserError::translated(t::ban_needs_reason));
    }
    if reason.chars().count() > MAX_BAN_REASON_CHARS {
        bail!(UserError::translated(|l| t::ban_reason_too_long(
            l,
            MAX_BAN_REASON_CHARS
        )));
    }
    if reason.contains(char::is_control) {
        bail!(UserError::translated(t::ban_reason_control));
    }
    Ok(())
}

/// Another instance's ban text made fit to store and show: control
/// characters become spaces, then it is trimmed and cut to `max` characters.
/// Never refuses: a ban must not be lost over its annotation.
pub fn clamp_ban_text(text: &str, max: usize) -> String {
    let spaced: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    spaced.trim().chars().take(max).collect()
}

/// Whether `name` is a repo path core itself could have given a repo:
/// `/`-separated segments of `[A-Za-z0-9._~-]`, none of them a dot segment or
/// starting with `-`. A peer's listing says what it likes, and the name ends
/// up in `/_remote/<peer>/<name>` links, in a mirror's path on disk and in a
/// git URL.
pub fn is_repo_name(name: &str) -> bool {
    name.len() <= MAX_REPO_NAME_LEN
        && name.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..")
                && !segment.starts_with('-')
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
        })
}

/// Another instance's one-line text made fit to show: [`clamp_ban_text`],
/// also without the direction overrides that let it rearrange the page's own
/// text around it.
pub fn clamp_peer_text(text: &str, max: usize) -> String {
    let plain: String = text
        .chars()
        .filter(
            |c| !matches!(c, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'),
        )
        .take(max.saturating_mul(4))
        .collect();
    clamp_ban_text(&plain, max)
}

/// Whether a peer may be reached over plain `http://`:
/// `allow_insecure_peers` in `gitquarry-federation.toml`. Peer calls carry
/// peer tokens and the sister-handshake secret, so `http://` would put them
/// on the wire in clear (CWE-319).
///
/// There is deliberately no exemption for loopback hosts: the same rule
/// judges URLs a remote peer gossips to us, where `http://127.0.0.1:…`
/// would point this instance at its own loopback services, and `localhost`
/// is only loopback as far as the resolver says. A same-host lab sets the
/// opt-in like any other lab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerTransport {
    /// `https://`, plus `ssh://` for a git URL. The default.
    SecureOnly,
    /// `http://` as well, for a lab or test setup.
    AllowInsecure,
}

/// A peer's or gossip candidate's `web_base_url` — dialed over HTTP for
/// `/_api/*` and `/_federation/*`, so only an HTTP scheme makes sense, and
/// plain `http://` only under [`PeerTransport::AllowInsecure`].
pub fn validate_web_base_url(url: &str, transport: PeerTransport) -> Result<()> {
    validate_url(url, &["https://", "http://"])?;
    require_secure_transport(url, transport)
}

/// A peer's or gossip candidate's `git_base_url` — handed to core's
/// `git fetch` for federation layer 2. `git://` is refused because no
/// gitquarry instance serves it any more (the daemon was dropped), so a
/// peer advertising one is either stale or not a gitquarry instance.
pub fn validate_git_base_url(url: &str, transport: PeerTransport) -> Result<()> {
    validate_url(url, &["https://", "http://", "ssh://"])?;
    require_secure_transport(url, transport)
}

/// The transport half of the validators above, on its own for a URL that
/// was already stored: a peer saved before `http://` was refused, or while
/// `allow_insecure_peers` was on. Every outbound peer call goes through it,
/// so such a peer is never sent a credential, only marked.
///
/// # Errors
///
/// Under [`PeerTransport::SecureOnly`], anything but `https://` or `ssh://`.
pub fn require_secure_transport(url: &str, transport: PeerTransport) -> Result<()> {
    if transport == PeerTransport::AllowInsecure || has_secure_scheme(url) {
        return Ok(());
    }
    let url = shown_url(url);
    bail!(UserError::translated(move |l| t::insecure_url(l, &url)))
}

/// The credentials half of the validators above, on its own for a peer stored
/// before they were refused. Whatever the transport, as core does on every
/// fetch: the password would go to whoever the URL names.
///
/// # Errors
///
/// A URL with a password, or with a user unless it is `ssh://`, and one that
/// can't be parsed, since nothing then says it has neither.
pub fn require_no_credentials(url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url).map_err(unparsable)?;
    if has_credentials(&parsed) {
        let url = shown_url(url);
        bail!(UserError::translated(move |l| t::stored_url_credentials(l, &url)));
    }
    Ok(())
}

/// Whether the peer stored with these URLs is still one to use: both of them
/// pass [`require_secure_transport`] and [`require_no_credentials`].
///
/// # Errors
///
/// What the first of them to fail says.
pub fn require_usable_peer(web_base_url: &str, git_base_url: &str, transport: PeerTransport) -> Result<()> {
    for url in [web_base_url, git_base_url] {
        require_secure_transport(url, transport)?;
        require_no_credentials(url)?;
    }
    Ok(())
}

fn unparsable(error: impl std::fmt::Display) -> UserError {
    let detail = error.to_string();
    UserError::translated(move |l| t::unparsable_url(l, &detail))
}

fn has_credentials(url: &reqwest::Url) -> bool {
    url.password().is_some() || (!url.username().is_empty() && url.scheme() != "ssh")
}

/// Refuses a URL whose host can only be internal: an address
/// [`gitquarry_wire::address::classify`] names, or `localhost`. Resolves
/// nothing, so a name that points inside passes; it is for a URL an operator
/// writes, not for one about to be dialed (`instance_client` checks those).
///
/// # Errors
///
/// Under [`PeerTransport::SecureOnly`], such a host.
pub fn require_public_host(url: &str, transport: PeerTransport) -> Result<()> {
    if transport == PeerTransport::AllowInsecure {
        return Ok(());
    }
    let parsed = reqwest::Url::parse(url.trim()).map_err(|e| anyhow::anyhow!("invalid instance URL ({e})"))?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let name = host.trim_end_matches('.');
    if name == "localhost" || name.ends_with(".localhost") {
        bail!("{host} is this machine, not an address other instances can reach");
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
        && let Some(class) = gitquarry_wire::address::classify(ip)
    {
        bail!("{ip} is a {class} address, which other instances refuse to dial");
    }
    Ok(())
}

fn has_secure_scheme(url: &str) -> bool {
    let url = url.trim();
    ["https://", "ssh://"]
        .iter()
        .any(|scheme| url.get(..scheme.len()).is_some_and(|s| s.eq_ignore_ascii_case(scheme)))
}

fn validate_url(url: &str, schemes: &'static [&'static str]) -> Result<()> {
    let url = url.trim();
    if url.is_empty() || url.len() > MAX_INSTANCE_URL_LEN {
        bail!(UserError::translated(|l| t::url_length(l, MAX_INSTANCE_URL_LEN)));
    }
    let Some(rest) = schemes.iter().find_map(|scheme| url.strip_prefix(scheme)) else {
        let (schemes, url) = (schemes.to_vec(), shown_url(url));
        bail!(UserError::translated(move |l| {
            t::url_scheme(l, &schemes.join(&format!(" {} ", t::or(l))), &url)
        }));
    };
    if rest.is_empty() || rest.starts_with('/') {
        let url = shown_url(url);
        bail!(UserError::translated(move |l| t::url_missing_host(l, &url)));
    }
    if url.contains(|c: char| c.is_control() || c.is_whitespace()) {
        let url = shown_url(url);
        bail!(UserError::translated(move |l| t::url_disallowed_characters(l, &url)));
    }
    require_plain_address(url)
}

/// A peer URL names a host and, for ssh, the account to log in as; nothing
/// else. A password in it would go to whoever it names and show up wherever
/// the URL is shown, so the refusal doesn't repeat the URL. The host and the
/// ssh user end up on ssh's command line in core, so both are held to
/// DNS-name characters and may not start with `-`, which ssh reads as an
/// option (git itself refuses that only since 2.17). Core's `peer_guard`
/// applies the same rule to whatever reaches it.
fn require_plain_address(url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url).map_err(unparsable)?;
    if has_credentials(&parsed) {
        bail!(UserError::translated(t::url_credentials));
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
        let url = url.to_string();
        bail!(UserError::translated(move |l| t::url_not_plain(l, &url)));
    }
    Ok(())
}

/// What a gossiped candidate must look like before it is dialed, stored or
/// relayed: the name and URLs a peer could be linked under, with its git service on
/// the host that answers at its web URL. Gossip only ever verifies that host,
/// so an instance whose git lives elsewhere is linked by an admin or not at
/// all, and is never passed on as if gossip vouched for it.
///
/// # Errors
///
/// A name [`crate::access::validate_new_peer_name`] refuses, either URL invalid
/// for `transport`, or the URLs on different hosts.
pub fn validate_gossip_candidate(
    name: &str,
    web_base_url: &str,
    git_base_url: &str,
    transport: PeerTransport,
) -> Result<()> {
    crate::access::validate_new_peer_name(name)?;
    validate_web_base_url(web_base_url, transport)?;
    validate_git_base_url(git_base_url, transport)?;
    require_same_host(web_base_url, git_base_url)
}

/// Whether `git_base_url` is on the host `web_base_url` is on — what a peer
/// that only gossip vouches for must keep to, since nothing else ties the
/// git service it names to the instance that answered at the web URL.
///
/// # Errors
///
/// Either URL unparsable, or the hosts differ (ports may).
pub fn require_same_host(web_base_url: &str, git_base_url: &str) -> Result<()> {
    let host = |url: &str| {
        reqwest::Url::parse(url.trim())
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
    };
    match (host(web_base_url), host(git_base_url)) {
        (Some(web), Some(git)) if web == git => Ok(()),
        _ => {
            let (git, web) = (git_base_url.to_string(), web_base_url.to_string());
            bail!(UserError::translated(move |l| t::git_host_mismatch(l, &git, &web)))
        }
    }
}

/// What tells one instance from another where instances are counted: the host
/// and port of its web URL. A name is whatever each side typed, and two
/// spellings of one URL (case, default port, trailing slash, path) reach the
/// same server. `None` for a URL without a host.
pub fn instance_key(web_base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(web_base_url.trim()).ok()?;
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    Some(format!("{host}:{}", url.port_or_known_default()?))
}
