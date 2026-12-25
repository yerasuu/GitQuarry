//! Why a call to a peer failed, typed so that the page a moderator sees can
//! word it in their language while the log keeps the English of
//! [`fmt::Display`].

use gitquarry_i18n::Locale;
use gitquarry_i18n::web::federation_peers as t;
use gitquarry_wire::address::AddressClass;
use reqwest::StatusCode;
use std::fmt;
use std::net::IpAddr;

/// Every `url` here must be [`gitquarry_wire::address::shown_url`]'s form of
/// it, since these sentences reach the log and the moderator's page.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum PeerCallError {
    InvalidUrl {
        url: String,
    },
    NoHost {
        url: String,
    },
    NoPort {
        url: String,
    },
    ResolveTimeout {
        host: String,
    },
    Unresolvable {
        host: String,
    },
    NoAddress {
        url: String,
    },
    InternalAddress {
        url: String,
        ip: IpAddr,
        class: AddressClass,
    },
    Unreachable {
        url: String,
    },
    Status {
        url: String,
        status: StatusCode,
    },
    TooLarge {
        url: String,
        max: usize,
    },
    TooManyRepos {
        url: String,
        max: usize,
    },
    TooManyBans {
        url: String,
        max: usize,
    },
    Interrupted {
        url: String,
    },
    Malformed {
        url: String,
    },
}

impl PeerCallError {
    pub fn in_locale(&self, locale: Locale) -> String {
        match self {
            Self::InvalidUrl { url } => t::call_invalid_url(locale, url),
            Self::NoHost { url } => t::call_no_host(locale, url),
            Self::NoPort { url } => t::call_no_port(locale, url),
            Self::ResolveTimeout { host } => t::call_resolve_timeout(locale, host),
            Self::Unresolvable { host } => t::call_unresolvable(locale, host),
            Self::NoAddress { url } => t::call_no_address(locale, url),
            Self::InternalAddress { url, ip, class } => {
                t::call_internal_address(locale, url, &ip.to_string(), &class_name(*class, locale))
            }
            Self::Unreachable { url } => t::call_unreachable(locale, url),
            Self::Status { url, status } => t::call_status(locale, url, status.as_u16()),
            Self::TooLarge { url, max } => t::call_too_large(locale, url, *max),
            Self::TooManyRepos { url, max } => t::call_too_many_repos(locale, url, *max),
            Self::TooManyBans { url, max } => t::call_too_many_bans(locale, url, *max),
            Self::Interrupted { url } => t::call_interrupted(locale, url),
            Self::Malformed { url } => t::call_malformed(locale, url),
        }
    }
}

fn class_name(class: AddressClass, locale: Locale) -> String {
    match class {
        AddressClass::Unspecified => t::address_unspecified(locale),
        AddressClass::Loopback => t::address_loopback(locale),
        AddressClass::Private => t::address_private(locale),
        AddressClass::SharedCgnat => t::address_shared(locale),
        AddressClass::LinkLocal => t::address_link_local(locale),
        AddressClass::Metadata => t::address_metadata(locale),
        AddressClass::Multicast => t::address_multicast(locale),
        AddressClass::Broadcast => t::address_broadcast(locale),
        AddressClass::Documentation => t::address_documentation(locale),
        AddressClass::Benchmarking => t::address_benchmarking(locale),
        AddressClass::Reserved => t::address_reserved(locale),
        // `AddressClass` is non-exhaustive: a class added later shows its
        // English name until it gets a sentence here.
        _ => class.to_string(),
    }
}

impl fmt::Display for PeerCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.in_locale(Locale::En))
    }
}

impl std::error::Error for PeerCallError {}
