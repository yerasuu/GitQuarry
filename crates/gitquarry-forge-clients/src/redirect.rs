//! Which redirect targets an asset download may follow, and the addresses
//! each hop is pinned to. The forge picks the target, so its name is
//! resolved here, every address checked with `gitquarry_wire::address` (the
//! same notion of "internal" webhooks and federation use), and the request
//! then connects to exactly those addresses: resolving again at connect time
//! would let a name that rebinds between the two reach an address never
//! checked.

use anyhow::{Result, anyhow};
use gitquarry_wire::address::{self, AddressClass, Cidr};
use reqwest::Url;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);

/// How a redirect target's host name becomes addresses; injectable so a
/// resolver with its own cache, or one pointing names at a local service,
/// can feed [`RedirectPolicy`].
#[async_trait::async_trait]
pub trait Resolver: Send + Sync {
    /// Every address `host` resolves to. Never called with an IP literal.
    async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>>;
}

/// The system resolver, through [`tokio::net::lookup_host`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemResolver;

#[async_trait::async_trait]
impl Resolver for SystemResolver {
    async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((host, 0))
            .await?
            .map(|addr| addr.ip())
            .collect())
    }
}

/// Where an asset download may be redirected. [`Default`] is the public
/// internet only, through [`SystemResolver`]: `https`, the default port, a
/// DNS name that is not `localhost`, no userinfo, and every address it
/// resolves to outside the classes `gitquarry_wire::address::classify`
/// forbids (loopback, private, link-local, CGNAT, multicast, documentation
/// and the rest, in their IPv4-mapped and other embedded IPv6 forms too).
///
/// `allow_cidrs` names networks the operator vouches for as targets of the one
/// forge this policy is given to, such as the storage of a GitHub Enterprise
/// Server on a private network; the caller must leave out ranges trusted for
/// any other forge, since this one picks where in them to send us. A target whose
/// addresses all fall in them may also use plain `http`, any port, or an IP
/// literal, since the destination is then one the operator chose. A cloud
/// metadata address is allowed only by an entry naming exactly that address
/// (see [`Cidr::is_exactly`]), not by a range around it.
pub struct RedirectPolicy {
    resolver: Arc<dyn Resolver>,
    allow_cidrs: Vec<Cidr>,
}

impl Default for RedirectPolicy {
    fn default() -> Self {
        RedirectPolicy::new(Arc::new(SystemResolver), Vec::new())
    }
}

impl RedirectPolicy {
    pub fn new(resolver: Arc<dyn Resolver>, allow_cidrs: Vec<Cidr>) -> Self {
        RedirectPolicy { resolver, allow_cidrs }
    }

    /// The addresses a GET of `url` must connect to, or why the hop is
    /// refused. Errors name the scheme, the host and an address class, never
    /// the path or query of a signed URL nor the address a name resolved
    /// to, since the text may be stored where the forge's side can read it.
    pub(crate) async fn pin(&self, url: &Url) -> Result<Vec<SocketAddr>> {
        let host = url.host_str().unwrap_or("");
        let refuse = |why: &str| anyhow!("release asset redirect to {}://{host} refused: {why}", url.scheme());
        if !url.username().is_empty() || url.password().is_some() {
            return Err(refuse("it carries credentials"));
        }
        if !matches!(url.scheme(), "http" | "https") {
            return Err(refuse("not https"));
        }
        let literal = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .ok();
        if host.is_empty() {
            return Err(refuse("not a DNS name"));
        }
        let domain = host.trim_end_matches('.').to_ascii_lowercase();
        if literal.is_none() && (domain == "localhost" || domain.ends_with(".localhost")) {
            return Err(refuse("a local name"));
        }
        let public_rule = || {
            if url.scheme() != "https" {
                Some("not https")
            } else if literal.is_some() {
                Some("not a DNS name")
            } else if url.port().is_some() {
                Some("not the default port")
            } else {
                None
            }
        };
        // With nothing the operator vouches for, no address can excuse a
        // break of the public rule, so the name is not even looked up.
        if self.allow_cidrs.is_empty()
            && let Some(why) = public_rule()
        {
            return Err(refuse(why));
        }
        let ips = match literal {
            Some(ip) => vec![ip],
            None => tokio::time::timeout(LOOKUP_TIMEOUT, self.resolver.lookup(host))
                .await
                .map_err(|_| refuse("its name did not resolve in time"))?
                .map_err(|_| refuse("its name could not be resolved"))?,
        };
        if ips.is_empty() {
            return Err(refuse("its name resolves to no address"));
        }
        if !ips.iter().all(|ip| self.vouched(*ip)) {
            if let Some(why) = public_rule() {
                return Err(refuse(why));
            }
            // Every address, not only the first: the client may pick any.
            if let Some(class) = ips
                .iter()
                .find_map(|ip| address::classify(*ip).filter(|_| !self.vouched(*ip)))
            {
                return Err(refuse(&format!("it resolves to a forbidden address: {class}")));
            }
        }
        let port = url.port_or_known_default().ok_or_else(|| refuse("it has no port"))?;
        Ok(ips.into_iter().map(|ip| SocketAddr::new(ip, port)).collect())
    }

    fn vouched(&self, ip: IpAddr) -> bool {
        match address::classify(ip) {
            Some(AddressClass::Metadata) => self.allow_cidrs.iter().any(|cidr| cidr.is_exactly(ip)),
            _ => self.allow_cidrs.iter().any(|cidr| cidr.contains(ip)),
        }
    }
}
