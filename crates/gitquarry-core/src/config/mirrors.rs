//! `[mirrors]`: what an external mirror's server-side downloads may reach, and
//! the memory git may take for them.

use gitquarry_wire::address::Cidr;
use serde::de::{Error, IgnoredAny};
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::num::NonZeroU32;

/// `[mirrors]` in `gitquarry.toml`. Optional; a malformed entry stops startup.
///
/// ```toml
/// [mirrors]
/// pack_max_memory_mib = 2048
///
/// [mirrors.forges."ghes.example.com"]
/// asset_trusted_cidrs = ["10.0.0.0/8"]
/// ```
#[derive(Debug, Clone, Default)]
pub struct MirrorsSection {
    pub asset_trust: AssetTrust,
    /// Most memory each git process that reads or writes the packs exchanged
    /// with a mirror's forge may take; the run it belongs to is stopped past it.
    /// No limit by default: what a legitimate one needs grows with the repo.
    pub pack_max_memory_mib: Option<NonZeroU32>,
}

impl MirrorsSection {
    /// [`Self::pack_max_memory_mib`] in bytes.
    pub fn pack_max_memory(&self) -> Option<u64> {
        self.pack_max_memory_mib.map(|mib| u64::from(mib.get()) << 20)
    }
}

/// What `gitquarry config check` prints of the section.
impl fmt::Display for MirrorsSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}; pack_max_memory_mib: ", self.asset_trust)?;
        match self.pack_max_memory_mib {
            Some(mib) => write!(f, "{mib}"),
            None => f.write_str("none"),
        }
    }
}

/// The networks a release asset download may be redirected into, per forge
/// host, for a GitHub Enterprise Server whose asset storage is on a private
/// network. Empty by default: redirect targets must be on the public internet.
/// Only these ranges lift that rule, and the HTTP(S)_PROXY settings do not
/// apply to redirect hops.
///
/// The ranges can only be read for one host at a time ([`Self::for_host`]):
/// the forge chooses the redirect target, so a range opened for one forge must
/// never reach the policy of another, which could have an internal answer
/// stored as an asset.
#[derive(Debug, Clone, Default)]
pub struct AssetTrust(BTreeMap<String, Vec<Cidr>>);

impl AssetTrust {
    /// The ranges declared for exactly `host`, without scheme or port; none
    /// for any other host, a subdomain included.
    pub fn for_host(&self, host: &str) -> &[Cidr] {
        host_key(host)
            .and_then(|key| self.0.get(&key))
            .map_or(&[], Vec::as_slice)
    }
}

/// Each host with its ranges, or `none`.
impl fmt::Display for AssetTrust {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("asset_trusted_cidrs: none");
        }
        f.write_str("asset_trusted_cidrs: ")?;
        for (n, (host, cidrs)) in self.0.iter().enumerate() {
            write!(f, "{}{host} -> ", if n == 0 { "" } else { "; " })?;
            if cidrs.is_empty() {
                f.write_str("none")?;
            }
            for (n, cidr) in cidrs.iter().enumerate() {
                write!(f, "{}{cidr}", if n == 0 { "" } else { ", " })?;
            }
        }
        Ok(())
    }
}

/// `host` as the map keys it: lower case, and an IP literal in its canonical
/// form with or without brackets. `None` for anything that is not a bare host.
fn host_key(host: &str) -> Option<String> {
    let literal = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = literal.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    let name = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    name.then(|| host.to_ascii_lowercase())
}

impl<'de> Deserialize<'de> for MirrorsSection {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        #[serde(default, deny_unknown_fields)]
        struct Section {
            /// The key before ranges belonged to a forge, kept only to say
            /// where its value goes now.
            asset_trusted_cidrs: Option<IgnoredAny>,
            pack_max_memory_mib: Option<NonZeroU32>,
            forges: BTreeMap<String, Forge>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Forge {
            asset_trusted_cidrs: Vec<String>,
        }
        let section = Section::deserialize(deserializer)?;
        if section.asset_trusted_cidrs.is_some() {
            return Err(D::Error::custom(
                "[mirrors] asset_trusted_cidrs is no longer accepted, because it opened its ranges to every forge: \
                 declare them for the forge host that needs them, as \
                 [mirrors.forges.\"ghes.example.com\"] asset_trusted_cidrs = [\"10.0.0.0/8\"]",
            ));
        }
        let mut trust = BTreeMap::new();
        for (host, forge) in section.forges {
            let key = host_key(&host).ok_or_else(|| {
                D::Error::custom(format!(
                    "[mirrors.forges.{host:?}] must name one forge host, without scheme, port, path or wildcard"
                ))
            })?;
            let cidrs = forge
                .asset_trusted_cidrs
                .iter()
                .map(|cidr| {
                    cidr.parse::<Cidr>()
                        .map_err(|e| D::Error::custom(format!("[mirrors.forges.{host:?}] asset_trusted_cidrs: {e}")))
                })
                .collect::<Result<_, _>>()?;
            if trust.insert(key, cidrs).is_some() {
                return Err(D::Error::custom(format!(
                    "[mirrors.forges.{host:?}] names a forge host already declared in another spelling"
                )));
            }
        }
        Ok(MirrorsSection {
            asset_trust: AssetTrust(trust),
            pack_max_memory_mib: section.pack_max_memory_mib,
        })
    }
}
