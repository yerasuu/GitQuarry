//! Outbound calls to *another gitquarry instance's* public federation API
//! (`/_api/*`, reached through that instance's own core-side proxy) —
//! peer-to-peer, never to this process's own core. Used today by
//! [`crate::domain::peer::add`]'s link-time verification; the gossip layer
//! (`docs/federation-binary-split-concept.md` section 5) reuses this same
//! client for its own independent re-verification of a gossiped candidate.

mod error;

pub use error::PeerCallError;

use crate::gossip::{AnnounceResponse, GossipCandidateWire};
use crate::sister::{BanEventWire, SisterBanEntry};
use crate::user_error::UserError;
use crate::validate::{PeerTransport, clamp_peer_text, is_repo_name, require_no_credentials, require_secure_transport};
use anyhow::{Context, Result, bail};
use gitquarry_i18n::web::remote_pulls;
use gitquarry_wire::address::{classify, shown_url};
use gitquarry_wire::{InstanceInfo, RepoSummary};
use reqwest::StatusCode;
use serde::de::{DeserializeOwned, Deserializer, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

/// A peer that doesn't answer within this long is treated as down for this
/// request — never lets one unreachable peer hang an admin's `/_peers` add
/// form, or a gossip tick, indefinitely.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest response body read from a peer. The biggest legitimate one is
/// `/_api/repos`, a few hundred bytes per repo; past this the peer is either
/// broken or trying to exhaust this process's memory.
pub const MAX_PEER_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Most repos read from a peer's `/_api/repos`, which isn't paginated. Past
/// the few hundred bytes a repo takes, [`MAX_PEER_RESPONSE_BYTES`] would not
/// reach this; entries of a few bytes each would be many times as many, at
/// several times their size in memory.
pub const MAX_PEER_REPOS: usize = 20_000;

/// `ssh://` has no port in the `url` crate's table of defaults.
const SSH_DEFAULT_PORT: u16 = 22;

/// [`require_secure_transport`]'s refusal without the peer's address or the
/// config key, neither of which is for whoever asked for the call.
fn insecure_peer() -> UserError {
    UserError::translated(gitquarry_i18n::web::federation_peers::peer_insecure)
}

/// [`require_no_credentials`]'s refusal, likewise.
fn credentials_in_url() -> UserError {
    UserError::translated(gitquarry_i18n::web::federation_peers::peer_url_credentials)
}

/// The URL of one peer call: dereferenced to dial it, displayed as
/// [`shown_url`] gives it, since every error below names the URL and ends up
/// in the log.
struct PeerUrl(String);

impl std::ops::Deref for PeerUrl {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PeerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&shown_url(&self.0))
    }
}

impl PeerUrl {
    fn unreachable(&self) -> PeerCallError {
        PeerCallError::Unreachable { url: self.to_string() }
    }

    fn refused(&self, status: reqwest::StatusCode) -> PeerCallError {
        PeerCallError::Status {
            url: self.to_string(),
            status,
        }
    }
}

/// `<web_base_url><path>` and a client that may only reach it — the one gate
/// every call below passes through, refused before anything is sent.
///
/// Peer URLs come from gossip and from peers themselves, so under
/// [`PeerTransport::SecureOnly`] the host is resolved here, every address
/// must be public ([`gitquarry_wire::address::classify`], the list core's
/// webhooks use), and the connection is pinned to those addresses: letting
/// reqwest resolve again would reach whatever the name points at by then.
/// [`PeerTransport::AllowInsecure`] is the lab opt-in and skips the address
/// check, since a lab's peers live on loopback or a private network.
///
/// Redirects are never followed: a `Location` is an address nobody checked,
/// and reqwest keeps `Authorization` across a scheme downgrade on the same
/// host and resends the body (the sister-handshake secret) on 307/308.
/// No proxy either, for the same reason as the pinning.
async fn peer_request(web_base_url: &str, path: &str, transport: PeerTransport) -> Result<(PeerUrl, reqwest::Client)> {
    require_secure_transport(web_base_url, transport).context(insecure_peer())?;
    require_no_credentials(web_base_url).context(credentials_in_url())?;
    let url = PeerUrl(format!("{}{path}", web_base_url.trim_end_matches('/')));
    let builder =
        reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let refused = format!(
                    "refusing to follow a peer redirect to {}",
                    shown_url(attempt.url().as_str())
                );
                attempt.error(refused)
            }));
    let builder = match transport {
        PeerTransport::AllowInsecure => builder,
        PeerTransport::SecureOnly => {
            let parsed =
                reqwest::Url::parse(&url).with_context(|| PeerCallError::InvalidUrl { url: url.to_string() })?;
            let port = parsed
                .port_or_known_default()
                .with_context(|| PeerCallError::NoPort { url: url.to_string() })?;
            let host = parsed
                .host_str()
                .with_context(|| PeerCallError::NoHost { url: url.to_string() })?;
            let (domain, ips) = public_addrs(&url.to_string(), host, port).await?;
            match domain {
                Some(domain) => {
                    let addrs: Vec<SocketAddr> = ips.into_iter().map(|ip| SocketAddr::new(ip, port)).collect();
                    builder.resolve_to_addrs(domain, &addrs)
                }
                None => builder,
            }
        }
    };
    let client = builder.build().context("building the federation HTTP client")?;
    Ok((url, client))
}

/// What `host` resolves to (the address itself for a literal, with no
/// name to pin), refused unless every address is public. `shown` names the
/// URL in the refusal.
async fn public_addrs<'a>(shown: &str, host: &'a str, port: u16) -> Result<(Option<&'a str>, Vec<IpAddr>)> {
    let literal = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .ok();
    let (domain, ips) = match literal {
        Some(ip) => (None, vec![ip]),
        None => {
            let ips: Vec<IpAddr> = tokio::time::timeout(REQUEST_TIMEOUT, tokio::net::lookup_host((host, port)))
                .await
                .with_context(|| PeerCallError::ResolveTimeout { host: host.to_string() })?
                .with_context(|| PeerCallError::Unresolvable { host: host.to_string() })?
                .map(|addr| addr.ip())
                .collect();
            (Some(host), ips)
        }
    };
    if ips.is_empty() {
        bail!(PeerCallError::NoAddress { url: shown.to_string() });
    }
    if let Some((ip, class)) = ips.iter().find_map(|ip| classify(*ip).map(|class| (ip, class))) {
        bail!(PeerCallError::InternalAddress {
            url: shown.to_string(),
            ip: *ip,
            class,
        });
    }
    Ok((domain, ips))
}

/// A peer's `git_base_url` held to the address rule [`peer_request`] holds
/// its web URL to, before the peer is stored: core runs `git fetch` against
/// it. Nothing is sent to it, and the answer says nothing about what the
/// name resolves to later, so core's `peer_guard` checks again, and pins,
/// on every fetch.
///
/// # Errors
///
/// Credentials in the URL. Under [`PeerTransport::SecureOnly`] also `http://`,
/// a host that doesn't resolve in time, or any internal address.
pub async fn check_git_base_url(git_base_url: &str, transport: PeerTransport) -> Result<()> {
    require_secure_transport(git_base_url, transport).context(insecure_peer())?;
    require_no_credentials(git_base_url).context(credentials_in_url())?;
    if transport == PeerTransport::AllowInsecure {
        return Ok(());
    }
    let shown = shown_url(git_base_url);
    let parsed =
        reqwest::Url::parse(git_base_url.trim()).with_context(|| PeerCallError::InvalidUrl { url: shown.clone() })?;
    let host = parsed
        .host_str()
        .with_context(|| PeerCallError::NoHost { url: shown.clone() })?;
    public_addrs(&shown, host, parsed.port_or_known_default().unwrap_or(SSH_DEFAULT_PORT)).await?;
    Ok(())
}

fn too_large(url: &PeerUrl) -> PeerCallError {
    PeerCallError::TooLarge {
        url: url.to_string(),
        max: MAX_PEER_RESPONSE_BYTES,
    }
}

/// The body, refused once it passes [`MAX_PEER_RESPONSE_BYTES`] instead of
/// buffered whole.
async fn read_capped(mut resp: reqwest::Response, url: &PeerUrl) -> Result<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_PEER_RESPONSE_BYTES as u64)
    {
        bail!(too_large(url));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| PeerCallError::Interrupted { url: url.to_string() })?
    {
        if body.len() + chunk.len() > MAX_PEER_RESPONSE_BYTES {
            bail!(too_large(url));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn read_json<T: DeserializeOwned>(resp: reqwest::Response, url: &PeerUrl) -> Result<T> {
    let body = read_capped(resp, url).await?;
    serde_json::from_slice(&body).with_context(|| PeerCallError::Malformed { url: url.to_string() })
}

/// Round-trips against `<web_base_url>/_api/instance` — called before a
/// peer/gossip candidate is ever persisted, so a dead or non-gitquarry URL
/// fails at that point with a clear error instead of sitting silently in
/// storage until the first browse/refresh attempt.
pub async fn verify_instance(web_base_url: &str, transport: PeerTransport) -> Result<InstanceInfo> {
    let (url, client) = peer_request(web_base_url, "/_api/instance", transport).await?;
    let resp = client.get(&*url).send().await.with_context(|| url.unreachable())?;
    if !resp.status().is_success() {
        bail!(url.refused(resp.status()));
    }
    read_json(resp, &url).await
}

/// How much of a peer's repo description and topics is kept: enough for the
/// one-line listings they are shown in.
const MAX_DESCRIPTION_CHARS: usize = 500;
const MAX_TOPICS: usize = 20;
const MAX_TOPIC_CHARS: usize = 50;

/// A peer's `/_api/repos`, kept up to [`MAX_PEER_REPOS`]. What is past it is
/// parsed without being held.
struct PeerListing {
    repos: Vec<RepoSummary>,
    over: bool,
}

impl<'de> Deserialize<'de> for PeerListing {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Entries;

        impl<'de> Visitor<'de> for Entries {
            type Value = PeerListing;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<PeerListing, A::Error> {
                let mut repos = Vec::new();
                while repos.len() < MAX_PEER_REPOS {
                    match seq.next_element()? {
                        Some(repo) => repos.push(repo),
                        None => return Ok(PeerListing { repos, over: false }),
                    }
                }
                let mut over = false;
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    over = true;
                }
                Ok(PeerListing { repos, over })
            }
        }

        deserializer.deserialize_seq(Entries)
    }
}

/// `<web_base_url>/_api/repos` — every repo the peer currently exposes,
/// without those whose name no gitquarry instance could have given a repo
/// ([`is_repo_name`]) and with its texts cut to size.
///
/// # Errors
///
/// A list of more than [`MAX_PEER_REPOS`] is refused whole: a shorter one
/// would read as the peer no longer having the rest.
pub async fn fetch_repos(web_base_url: &str, transport: PeerTransport) -> Result<Vec<RepoSummary>> {
    let (url, client) = peer_request(web_base_url, "/_api/repos", transport).await?;
    let resp = client.get(&*url).send().await.with_context(|| url.unreachable())?;
    if !resp.status().is_success() {
        bail!(url.refused(resp.status()));
    }
    let listed: PeerListing = read_json(resp, &url).await?;
    if listed.over {
        bail!(PeerCallError::TooManyRepos {
            url: url.to_string(),
            max: MAX_PEER_REPOS,
        });
    }
    Ok(listed
        .repos
        .into_iter()
        .filter(|repo| is_repo_name(&repo.name))
        .map(|repo| RepoSummary {
            description: repo
                .description
                .map(|text| clamp_peer_text(&text, MAX_DESCRIPTION_CHARS)),
            topics: repo
                .topics
                .iter()
                .take(MAX_TOPICS)
                .map(|topic| clamp_peer_text(topic, MAX_TOPIC_CHARS))
                .collect(),
            ..repo
        })
        .collect())
}

/// `POST <web_base_url>/_federation/gossip/announce` — one gossip round
/// trip against another instance: tells it about `self_info` plus a
/// sample of what we already know, gets back its own current table
/// (anti-entropy push-pull). Reached through *that* instance's own core
/// proxy, same as every other `/_api/*`/`/_federation/*` call — never
/// loopback, this is genuinely peer-to-peer over the public internet.
pub async fn announce(
    web_base_url: &str,
    self_info: &GossipCandidateWire,
    known_peers: &[GossipCandidateWire],
    transport: PeerTransport,
) -> Result<AnnounceResponse> {
    let (url, client) = peer_request(web_base_url, "/_federation/gossip/announce", transport).await?;
    let resp = client
        .post(&*url)
        .json(&serde_json::json!({ "instance": self_info, "known_peers": known_peers }))
        .send()
        .await
        .with_context(|| url.unreachable())?;
    if !resp.status().is_success() {
        bail!(url.refused(resp.status()));
    }
    read_json(resp, &url).await
}

/// `GET <web_base_url>/_federation/gossip/peers` — the peers a linked peer
/// vouches for, fetched by this instance itself so that what it returns can
/// be attributed to that peer (`gossip::run_auto_link_tick`). Only an answer
/// marked [`AnnounceResponse::vouched`] is that peer's own word.
pub async fn fetch_gossip_peers(web_base_url: &str, transport: PeerTransport) -> Result<AnnounceResponse> {
    let (url, client) = peer_request(web_base_url, "/_federation/gossip/peers", transport).await?;
    let resp = client.get(&*url).send().await.with_context(|| url.unreachable())?;
    if !resp.status().is_success() {
        bail!(url.refused(resp.status()));
    }
    read_json(resp, &url).await
}

/// `GET <web_base_url>/_federation/gossip/peers?confirm=<name>&at=<web_base_url>`
/// — whether the instance there goes by `name` and by that URL. `false` too
/// from one that predates the question and answers with its list.
///
/// # Errors
///
/// When nothing there answers as an instance would.
pub async fn confirm_name(web_base_url: &str, name: &str, transport: PeerTransport) -> Result<bool> {
    let (url, client) = peer_request(web_base_url, "/_federation/gossip/peers", transport).await?;
    let asked = reqwest::Url::parse_with_params(&url, [("confirm", name), ("at", web_base_url)])
        .with_context(|| PeerCallError::InvalidUrl { url: url.to_string() })?;
    let resp = client.get(asked).send().await.with_context(|| url.unreachable())?;
    if !resp.status().is_success() {
        bail!(url.refused(resp.status()));
    }
    let answer: AnnounceResponse = read_json(resp, &url).await?;
    Ok(answer.confirmed)
}

/// `POST <web_base_url>/_api/pulls/comment` — federation layer 4's PR-proxy
/// write, using the viewer's own linked [`crate::access::PeerCredential`]
/// as the bearer secret. Peer-to-peer, same as every other call in this
/// module; the peer's own `/_api/pulls/comment` is what actually decides
/// whether `credential_secret` grants write access to `repo_name`.
///
/// # Errors
///
/// A refusal is a [`UserError`] with the peer's status but not its body,
/// which is another instance's text and goes nowhere near this one's users.
///
/// Any other error may come after the peer took it, see [`may_be_done`].
pub async fn post_comment(
    web_base_url: &str,
    repo_name: &str,
    number: u64,
    body: &str,
    credential_secret: &str,
    transport: PeerTransport,
) -> Result<()> {
    let (url, client) = peer_request(web_base_url, "/_api/pulls/comment", transport).await?;
    let resp = client
        .post(&*url)
        .bearer_auth(credential_secret)
        .json(&serde_json::json!({ "repo": repo_name, "number": number, "body": body }))
        .send()
        .await
        .with_context(|| url.unreachable())?;
    let status = resp.status();
    // After which it may have been stored.
    if status.is_server_error() {
        bail!(url.refused(status));
    }
    if !status.is_success() {
        let shown = UserError::translated(move |l| remote_pulls::comment_refused(l, status.as_u16()));
        return Err(anyhow::Error::new(url.refused(status)).context(shown));
    }
    Ok(())
}

/// Whether the peer may have done what [`post_comment`] or
/// [`open_merge_request`] asked although it ended in `error`: it got the
/// request, and neither refused nor confirmed it.
pub fn may_be_done(error: &anyhow::Error) -> bool {
    if error.is::<UserError>() {
        return false;
    }
    match error.downcast_ref::<PeerCallError>() {
        Some(PeerCallError::Unreachable { .. }) => !error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_connect),
        Some(
            PeerCallError::Status { .. }
            | PeerCallError::TooLarge { .. }
            | PeerCallError::TooManyRepos { .. }
            | PeerCallError::Interrupted { .. }
            | PeerCallError::Malformed { .. },
        ) => true,
        Some(
            PeerCallError::InvalidUrl { .. }
            | PeerCallError::NoHost { .. }
            | PeerCallError::NoPort { .. }
            | PeerCallError::ResolveTimeout { .. }
            | PeerCallError::Unresolvable { .. }
            | PeerCallError::NoAddress { .. }
            | PeerCallError::InternalAddress { .. },
        )
        | None => false,
    }
}

/// The body of a peer's `POST /_api/pulls`.
#[derive(Serialize)]
pub struct NewPeerMerge<'a> {
    pub repo: &'a str,
    /// A fork of `repo` on the same peer; empty for `repo` itself.
    pub source_repo: &'a str,
    pub source_branch: &'a str,
    pub target_branch: &'a str,
    pub title: &'a str,
    pub description: &'a str,
}

/// `POST <web_base_url>/_api/pulls` — opens a merge request on the peer as the
/// owner of `credential_secret`, and returns its number there. The peer decides
/// what the token covers, as in [`post_comment`].
///
/// # Errors
///
/// A refusal is a [`UserError`] without the peer's own words. One for the repo
/// or the token reads the same whichever it was: a peer that tells them apart
/// would otherwise tell a repo the token can't see from one that isn't there.
///
/// Any other error may come after the peer opened it, see [`may_be_done`].
pub async fn open_merge_request(
    web_base_url: &str,
    new: &NewPeerMerge<'_>,
    credential_secret: &str,
    transport: PeerTransport,
) -> Result<u64> {
    #[derive(serde::Deserialize)]
    struct Opened {
        number: u64,
    }
    let (url, client) = peer_request(web_base_url, "/_api/pulls", transport).await?;
    let resp = client
        .post(&*url)
        .bearer_auth(credential_secret)
        .json(new)
        .send()
        .await
        .with_context(|| url.unreachable())?;
    let status = resp.status();
    let shown = match status {
        _ if status.is_success() => return Ok(read_json::<Opened>(resp, &url).await?.number),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => {
            UserError::translated(remote_pulls::create_no_access)
        }
        StatusCode::UNPROCESSABLE_ENTITY => UserError::translated(remote_pulls::create_invalid),
        // After which it may have been opened.
        _ if status.is_server_error() => bail!(url.refused(status)),
        _ => UserError::translated(move |l| remote_pulls::create_refused(l, status.as_u16())),
    };
    Err(anyhow::Error::new(url.refused(status)).context(shown))
}

/// `POST <web_base_url>/_federation/sister/handshake` — the initiator's
/// side of section 7's mutual-consent handshake. `Ok(true)` means the
/// other side already had `sister_requested` set for us too, and the
/// shared `secret` is now confirmed on both sides.
pub async fn sister_handshake(
    web_base_url: &str,
    my_name: &str,
    secret: &str,
    transport: PeerTransport,
) -> Result<bool> {
    let (url, client) = peer_request(web_base_url, "/_federation/sister/handshake", transport).await?;
    let resp = client
        .post(&*url)
        .json(&serde_json::json!({ "instance_name": my_name, "secret": secret }))
        .send()
        .await
        .with_context(|| url.unreachable())?;
    if !resp.status().is_success() {
        bail!(url.refused(resp.status()));
    }
    #[derive(serde::Deserialize)]
    struct Resp {
        ok: bool,
    }
    let resp: Resp = read_json(resp, &url).await?;
    Ok(resp.ok)
}

/// `POST <web_base_url>/_federation/sister/verify` — the receiving side's
/// dial-back during a handshake: asks the instance at the peer's
/// *registered* URL whether it really staged `secret` for `my_name`. A
/// handshake body names its sender but can't prove it; only the real peer
/// can answer `true` here.
pub async fn verify_sister_secret(
    web_base_url: &str,
    my_name: &str,
    secret: &str,
    transport: PeerTransport,
) -> Result<bool> {
    let (url, client) = peer_request(web_base_url, "/_federation/sister/verify", transport).await?;
    let resp = client
        .post(&*url)
        .json(&serde_json::json!({ "instance_name": my_name, "secret": secret }))
        .send()
        .await
        .with_context(|| url.unreachable())?;
    if !resp.status().is_success() {
        bail!(url.refused(resp.status()));
    }
    #[derive(serde::Deserialize)]
    struct Resp {
        ok: bool,
    }
    let resp: Resp = read_json(resp, &url).await?;
    Ok(resp.ok)
}

/// `POST <web_base_url>/_federation/sister/ban-event` — pushed immediately
/// on every local ban/unban to each currently-confirmed sister
/// (`sister::push_ban_event`).
pub async fn send_sister_ban_event(
    web_base_url: &str,
    secret: &str,
    event: &BanEventWire,
    transport: PeerTransport,
) -> Result<()> {
    let (url, client) = peer_request(web_base_url, "/_federation/sister/ban-event", transport).await?;
    let resp = client
        .post(&*url)
        .bearer_auth(secret)
        .json(event)
        .send()
        .await
        .with_context(|| url.unreachable())?;
    if !resp.status().is_success() {
        bail!(url.refused(resp.status()));
    }
    Ok(())
}

/// `POST <web_base_url>/_federation/sister/end`: tells a sister that the
/// relationship is over here ([`crate::sister::EndNotice`]).
pub async fn send_sister_end(web_base_url: &str, secret: &str, transport: PeerTransport) -> Result<()> {
    let (url, client) = peer_request(web_base_url, "/_federation/sister/end", transport).await?;
    let resp = client
        .post(&*url)
        .bearer_auth(secret)
        .send()
        .await
        .with_context(|| url.unreachable())?;
    if !resp.status().is_success() {
        bail!(url.refused(resp.status()));
    }
    Ok(())
}

/// `GET <web_base_url>/_federation/sister/bans` — the periodic
/// reconciliation pull (`sister::reconcile_with_sister`), full current ban
/// list, not just what changed since last time.
pub async fn fetch_sister_bans(
    web_base_url: &str,
    secret: &str,
    transport: PeerTransport,
) -> Result<Vec<SisterBanEntry>> {
    let (url, client) = peer_request(web_base_url, "/_federation/sister/bans", transport).await?;
    let resp = client
        .get(&*url)
        .bearer_auth(secret)
        .send()
        .await
        .with_context(|| url.unreachable())?;
    if !resp.status().is_success() {
        bail!(url.refused(resp.status()));
    }
    read_json(resp, &url).await
}
