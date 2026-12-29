use gitquarry_wire::address::{self, AddressClass, Cidr};
use serde::{Deserialize, Deserializer};
use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Longest destination URL accepted, in bytes.
pub const MAX_URL_LEN: usize = 2048;

/// Where webhooks may be delivered: `[webhooks]` in `gitquarry.toml`, or
/// [`Default`] (https only, no private destination) when the table is absent.
///
/// An address in a forbidden [`AddressClass`] is allowed only when it falls
/// in `allow_cidrs`, or the destination's host name is listed in
/// `allow_hosts`. [`AddressClass::Metadata`] is the exception: neither a range
/// around it nor `allow_hosts` allows it, only `allow_cidrs` naming that exact
/// address, because an operator opening `169.254.0.0/16` or `10.0.0.0/8` for
/// an internal receiver has not thereby chosen to hand repo owners the
/// instance's cloud credentials. `allow_http` changes the scheme rule only.
#[derive(Debug, Clone, Default)]
pub struct DestinationPolicy {
    allow_http: bool,
    allow_hosts: BTreeSet<String>,
    allow_cidrs: Vec<Cidr>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Section {
    allow_http: bool,
    allow_hosts: Vec<String>,
    allow_cidrs: Vec<String>,
}

impl<'de> Deserialize<'de> for DestinationPolicy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let section = Section::deserialize(deserializer)?;
        DestinationPolicy::from_section(section).map_err(serde::de::Error::custom)
    }
}

impl DestinationPolicy {
    fn from_section(section: Section) -> Result<Self, String> {
        let allow_hosts = section
            .allow_hosts
            .iter()
            .map(|host| {
                let lower = host.to_ascii_lowercase();
                match parse_host(&lower) {
                    Ok(None) => Ok(lower),
                    Ok(Some(_)) | Err(DestinationError::OddIpLiteral) => Err(format!(
                        "allow_hosts entry `{host}` is an address: list it in allow_cidrs"
                    )),
                    Err(e) => Err(format!("allow_hosts entry `{host}` is not a host name: {e}")),
                }
            })
            .collect::<Result<_, _>>()?;
        let allow_cidrs = section
            .allow_cidrs
            .iter()
            .map(|cidr| cidr.parse().map_err(|e| format!("allow_cidrs: {e}")))
            .collect::<Result<_, _>>()?;
        Ok(DestinationPolicy {
            allow_http: section.allow_http,
            allow_hosts,
            allow_cidrs,
        })
    }

    /// Checks a destination URL's syntax against this policy, without any
    /// DNS lookup: `https://` (or `http://` with `allow_http`), a host, no
    /// userinfo, no fragment, a port from 1 to 65535, printable ASCII only, at
    /// most [`MAX_URL_LEN`] bytes. A literal IP host must be a dotted quad or
    /// a bracketed IPv6 address; the shorthand forms some resolvers accept
    /// (`127.1`, `0x7f000001`, `2130706433`, `017.0.0.1`) are refused.
    ///
    /// # Errors
    ///
    /// Every syntax variant of [`DestinationError`]; none quotes the URL,
    /// which may carry a secret in its path or query.
    pub fn validate_url(&self, url: &str) -> Result<ParsedDestination, DestinationError> {
        if url.len() > MAX_URL_LEN {
            return Err(DestinationError::TooLong);
        }
        // `\` is refused too: a WHATWG parser reads it as `/` in an http(s)
        // URL, so it would see another authority than the one checked here.
        if !url.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
            return Err(DestinationError::InvalidCharacter);
        }
        let (scheme, rest) = url.split_once("://").ok_or(DestinationError::UnsupportedScheme)?;
        let default_port = match scheme.to_ascii_lowercase().as_str() {
            "https" => 443,
            "http" if self.allow_http => 80,
            "http" => return Err(DestinationError::HttpNotAllowed),
            _ => return Err(DestinationError::UnsupportedScheme),
        };
        if url.contains('#') {
            return Err(DestinationError::Fragment);
        }
        let authority = rest.split(['/', '?']).next().unwrap_or_default();
        if authority.contains('@') {
            return Err(DestinationError::Credentials);
        }
        let (host, ip, port) = match authority.strip_prefix('[') {
            Some(bracketed) => {
                let (v6, after) = bracketed.split_once(']').ok_or(DestinationError::InvalidHost)?;
                let v6 = v6.parse::<Ipv6Addr>().map_err(|_| DestinationError::InvalidHost)?;
                let port = match after {
                    "" => None,
                    _ => Some(after.strip_prefix(':').ok_or(DestinationError::InvalidHost)?),
                };
                (v6.to_string(), Some(IpAddr::V6(v6)), port)
            }
            None => {
                let (host, port) = match authority.split_once(':') {
                    Some((host, port)) => (host, Some(port)),
                    None => (authority, None),
                };
                if port.is_some_and(|port| port.contains(':')) {
                    return Err(DestinationError::InvalidHost);
                }
                if host.is_empty() {
                    return Err(DestinationError::MissingHost);
                }
                let ip = parse_host(host)?;
                (host.to_ascii_lowercase(), ip, port)
            }
        };
        let port = match port {
            None => default_port,
            Some(port) => parse_port(port)?,
        };
        Ok(ParsedDestination {
            url: url.to_owned(),
            host,
            ip,
            port,
        })
    }

    /// Resolves `destination` and returns the addresses delivery must
    /// connect to, every one of them allowed by this policy, each with the
    /// destination's port.
    ///
    /// The caller must connect only to these addresses (pinning them, e.g.
    /// with `reqwest::ClientBuilder::resolve_to_addrs`) while still sending
    /// [`ParsedDestination::host`] as `Host` and TLS SNI and verifying the
    /// certificate against it, and must not follow redirects: resolving the
    /// name again at connect time, or following a `Location`, would reach an
    /// address this check never saw (DNS rebinding, a redirect to
    /// `169.254.169.254`).
    ///
    /// # Errors
    ///
    /// [`DestinationError::Forbidden`] when any resolved address is forbidden
    /// and not allowed, even if others are public, since the client could
    /// pick that one; [`DestinationError::Lookup`] and
    /// [`DestinationError::NoAddresses`] when the name doesn't resolve.
    pub async fn resolve(
        &self,
        destination: &ParsedDestination,
        resolver: &dyn Resolver,
    ) -> Result<Vec<SocketAddr>, DestinationError> {
        let ips = match destination.ip {
            Some(ip) => vec![ip],
            None => resolver
                .lookup(&destination.host)
                .await
                .map_err(DestinationError::Lookup)?,
        };
        if ips.is_empty() {
            return Err(DestinationError::NoAddresses);
        }
        let mut addrs = Vec::with_capacity(ips.len());
        for ip in ips {
            self.check_address(destination, ip)?;
            addrs.push(SocketAddr::new(ip, destination.port));
        }
        Ok(addrs)
    }

    /// [`Self::validate_url`] then [`Self::resolve`]: what saving a webhook
    /// checks, and what delivery has to check again before every send, since
    /// by then the name may resolve somewhere else.
    ///
    /// # Errors
    ///
    /// Those of [`Self::validate_url`] and [`Self::resolve`].
    pub async fn check(&self, url: &str, resolver: &dyn Resolver) -> Result<CheckedDestination, DestinationError> {
        let destination = self.validate_url(url)?;
        let addresses = self.resolve(&destination, resolver).await?;
        Ok(CheckedDestination { destination, addresses })
    }

    fn check_address(&self, destination: &ParsedDestination, ip: IpAddr) -> Result<(), DestinationError> {
        let Some(class) = address::classify(ip) else {
            return Ok(());
        };
        let allowed = match class {
            AddressClass::Metadata => self.allow_cidrs.iter().any(|cidr| cidr.is_exactly(ip)),
            _ => self.allow_hosts.contains(&destination.host) || self.allow_cidrs.iter().any(|cidr| cidr.contains(ip)),
        };
        if allowed {
            Ok(())
        } else {
            Err(DestinationError::Forbidden { address: ip, class })
        }
    }
}

/// `https only; allow_hosts: a, b; allow_cidrs: none`, for `config check`.
impl fmt::Display for DestinationPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.allow_http { "http allowed" } else { "https only" })?;
        f.write_str("; allow_hosts: ")?;
        write_list(f, self.allow_hosts.iter())?;
        f.write_str("; allow_cidrs: ")?;
        write_list(f, self.allow_cidrs.iter())
    }
}

fn write_list<T: fmt::Display>(f: &mut fmt::Formatter<'_>, items: impl ExactSizeIterator<Item = T>) -> fmt::Result {
    if items.len() == 0 {
        return f.write_str("none");
    }
    for (i, item) in items.enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "{item}")?;
    }
    Ok(())
}

/// A destination URL that passed [`DestinationPolicy::validate_url`]. Its
/// addresses are not checked until [`DestinationPolicy::resolve`].
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedDestination {
    url: String,
    host: String,
    ip: Option<IpAddr>,
    port: u16,
}

impl std::fmt::Debug for ParsedDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive on purpose: a new field has to be judged here for whether it may be printed.
        let Self { url: _, host, ip, port } = self;
        f.debug_struct("ParsedDestination")
            .field("url", &"***")
            .field("host", host)
            .field("ip", ip)
            .field("port", port)
            .finish()
    }
}

impl ParsedDestination {
    /// The URL as given, to send the request to.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The host, lowercased, without brackets for an IPv6 literal: what
    /// `Host`, SNI and certificate verification use.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The explicit port, or the scheme's default.
    pub fn port(&self) -> u16 {
        self.port
    }
}

/// A destination [`DestinationPolicy::check`] accepted, with the addresses
/// a delivery must pin (see [`DestinationPolicy::resolve`]).
#[derive(Debug)]
pub struct CheckedDestination {
    pub destination: ParsedDestination,
    pub addresses: Vec<SocketAddr>,
}

/// How [`DestinationPolicy::resolve`] turns a host name into addresses;
/// injectable so that tests, or a resolver with its own cache, can feed it.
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

/// Why a destination is refused.
#[derive(Debug)]
#[non_exhaustive]
pub enum DestinationError {
    TooLong,
    /// A control character, whitespace, non-ASCII or `\`.
    InvalidCharacter,
    UnsupportedScheme,
    HttpNotAllowed,
    /// Userinfo (`user:pass@`) in the authority.
    Credentials,
    Fragment,
    MissingHost,
    InvalidHost,
    /// A numeric host that isn't a dotted quad.
    OddIpLiteral,
    InvalidPort,
    Lookup(std::io::Error),
    NoAddresses,
    Forbidden {
        address: IpAddr,
        class: AddressClass,
    },
}

impl fmt::Display for DestinationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DestinationError::TooLong => write!(f, "the URL is longer than {MAX_URL_LEN} bytes"),
            DestinationError::InvalidCharacter => {
                f.write_str("the URL holds a control, whitespace, non-ASCII or `\\` character")
            }
            DestinationError::UnsupportedScheme => f.write_str("the URL must start with https://"),
            DestinationError::HttpNotAllowed => f.write_str("http:// is not allowed on this server; use https://"),
            DestinationError::Credentials => f.write_str("credentials in the URL are not accepted"),
            DestinationError::Fragment => f.write_str("the URL must not have a fragment (#...)"),
            DestinationError::MissingHost => f.write_str("the URL has no host"),
            DestinationError::InvalidHost => f.write_str("the URL's host is not a valid name or address"),
            DestinationError::OddIpLiteral => {
                f.write_str("a numeric host must be a dotted-quad IPv4 or a bracketed IPv6 address")
            }
            DestinationError::InvalidPort => f.write_str("the URL's port must be a number from 1 to 65535"),
            DestinationError::Lookup(e) => write!(f, "the host doesn't resolve: {e}"),
            DestinationError::NoAddresses => f.write_str("the host resolves to no address"),
            DestinationError::Forbidden { address, class } => {
                write!(
                    f,
                    "the host resolves to {address}, a {class} address this server doesn't deliver to"
                )
            }
        }
    }
}

impl std::error::Error for DestinationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DestinationError::Lookup(e) => Some(e),
            _ => None,
        }
    }
}

/// An unbracketed host: `Some` for a dotted quad, `None` for a DNS name.
/// A WHATWG URL parser reads a host whose last label (past one trailing dot)
/// is numeric as an IPv4 address in a shorthand form (`127.1`, `0x7f.1`,
/// `2130706433`, `017.0.0.1`), so such a host is refused rather than checked
/// as a name it isn't.
fn parse_host(host: &str) -> Result<Option<IpAddr>, DestinationError> {
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        return Ok(Some(IpAddr::V4(v4)));
    }
    let last = host
        .strip_suffix('.')
        .unwrap_or(host)
        .rsplit('.')
        .next()
        .unwrap_or_default();
    let hex = last.strip_prefix("0x").or_else(|| last.strip_prefix("0X"));
    let numeric = match hex {
        Some(hex) => hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()),
    };
    if numeric {
        return Err(DestinationError::OddIpLiteral);
    }
    let valid_label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if host.len() > 253 || !host.split('.').all(valid_label) {
        return Err(DestinationError::InvalidHost);
    }
    Ok(None)
}

fn parse_port(port: &str) -> Result<u16, DestinationError> {
    if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DestinationError::InvalidPort);
    }
    port.parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or(DestinationError::InvalidPort)
}
