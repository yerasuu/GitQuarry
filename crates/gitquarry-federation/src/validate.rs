//! Hand-rolled, dependency-free validation for the handful of free-text
//! fields this crate stores — same charset-and-prefix style as
//! `gitquarry-core`'s own `validate.rs` (not shared: this crate never links
//! against core, by design — see the workspace split doc).

use anyhow::{Result, bail};

const MAX_INSTANCE_URL_LEN: usize = 512;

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
    bail!(
        "peer uses http:// and insecure peers are not allowed: {url} (re-add it with https://, or set \
         allow_insecure_peers = true in gitquarry-federation.toml for a lab)"
    )
}

fn has_secure_scheme(url: &str) -> bool {
    let url = url.trim();
    ["https://", "ssh://"]
        .iter()
        .any(|scheme| url.get(..scheme.len()).is_some_and(|s| s.eq_ignore_ascii_case(scheme)))
}

fn validate_url(url: &str, schemes: &[&str]) -> Result<()> {
    let url = url.trim();
    if url.is_empty() || url.len() > MAX_INSTANCE_URL_LEN {
        bail!("empty or too-long instance URL (max {MAX_INSTANCE_URL_LEN})");
    }
    let rest = schemes
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme))
        .ok_or_else(|| anyhow::anyhow!("invalid instance URL (expected {}): {url}", schemes.join(" or ")))?;
    if rest.is_empty() || rest.starts_with('/') {
        bail!("invalid instance URL (missing host): {url}");
    }
    if url.contains(|c: char| c.is_control() || c.is_whitespace()) {
        bail!("invalid instance URL (disallowed characters): {url}");
    }
    Ok(())
}
