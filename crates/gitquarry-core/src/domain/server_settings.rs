//! Changing the instance's settings, one section at a time: what each one
//! accepts, and the [`ServerSettings`] a change to it makes. Same boundary as
//! [`super::repo`]: the caller authenticates, stores the result with
//! [`crate::storage::settings::put_settings`] and the etag it read, and writes
//! the audit entry.
//!
//! A section starts from what is stored (`of`) and says what it wants
//! (`apply`), so a caller that changes one field leaves the others alone.

use crate::backup::dest::Dest;
use crate::backup::inventory::Selection;
use crate::config::Config;
use crate::mirror::gc::{parse_age, parse_size};
use crate::storage::entities::ServerSettings;
use anyhow::Context;
use gitquarry_auth_crypto::webauthn::RelyingParty;
use gitquarry_i18n::Locale;
use gitquarry_wire::without_contents;
use std::fmt;
use std::path::Path;

/// What a section doesn't accept.
#[derive(Debug)]
#[non_exhaustive]
pub enum SettingsError {
    PublicUrl,
    /// One of the mirrors cache's limits isn't an age or a size.
    CacheLimit(anyhow::Error),
    /// The first entry that isn't a host pattern.
    MirrorHost(String),
    /// Some of the four OIDC fields without the others.
    OidcIncomplete,
    BackupDestination(anyhow::Error),
    BackupInterval(anyhow::Error),
}

impl SettingsError {
    pub fn text(&self, locale: Locale) -> String {
        use gitquarry_i18n::shared::settings::{invalid_mirror_host_pattern, oidc_fields_go_together};
        match self {
            SettingsError::PublicUrl => gitquarry_i18n::web::settings::settings_public_url_invalid(locale),
            SettingsError::CacheLimit(e) => e.to_string(),
            SettingsError::MirrorHost(host) => invalid_mirror_host_pattern(locale, host),
            SettingsError::OidcIncomplete => oidc_fields_go_together(locale),
            SettingsError::BackupDestination(e) => without_contents(e),
            SettingsError::BackupInterval(e) => format!("interval: {e:#}"),
        }
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text(Locale::En))
    }
}

impl std::error::Error for SettingsError {}

/// A section that wasn't accepted, with the settings it asked for: for a form
/// to show again as it was filled in, never to store.
#[derive(Debug)]
pub struct Refused {
    pub error: SettingsError,
    pub unsaved: Box<ServerSettings>,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for Refused {}

fn checked(settings: ServerSettings, check: Result<(), SettingsError>) -> Result<ServerSettings, Refused> {
    match check {
        Ok(()) => Ok(settings),
        Err(error) => Err(Refused {
            error,
            unsaved: Box::new(settings),
        }),
    }
}

/// The names of the stored fields that differ, as the audit entry of a change
/// lists them. Never the values, because one of them is a secret.
///
/// # Errors
///
/// The settings couldn't be serialized.
pub fn changed_fields(before: &ServerSettings, after: &ServerSettings) -> anyhow::Result<Vec<String>> {
    let (before, after) = (serde_json::to_value(before)?, serde_json::to_value(after)?);
    let after = after.as_object().context("the settings are not an object")?;
    Ok(after
        .iter()
        .filter(|(name, value)| before.get(name.as_str()) != Some(value))
        .map(|(name, _)| name.clone())
        .collect())
}

/// The addresses the server listens on and the one it is reached at.
pub struct Network {
    pub web_bind: Option<String>,
    pub ssh_bind: Option<String>,
    pub public_url: Option<String>,
}

impl Network {
    pub fn of(settings: &ServerSettings) -> Self {
        Self {
            web_bind: settings.web_bind.clone(),
            ssh_bind: settings.ssh_bind.clone(),
            public_url: settings.public_url.clone(),
        }
    }

    /// Checked here so everything that reads the stored `public_url` (the
    /// passkey routes) can take it as a valid relying party.
    ///
    /// # Errors
    ///
    /// [`SettingsError::PublicUrl`].
    pub fn apply(self, current: ServerSettings) -> Result<ServerSettings, Refused> {
        let check = match &self.public_url {
            Some(url) if RelyingParty::from_public_url(url).is_err() => Err(SettingsError::PublicUrl),
            _ => Ok(()),
        };
        let settings = ServerSettings {
            web_bind: self.web_bind,
            ssh_bind: self.ssh_bind,
            public_url: self.public_url,
            ..current
        };
        checked(settings, check)
    }
}

/// Where repos are materialized and how much of that is kept.
pub struct MirrorsCache {
    pub dir: Option<String>,
    pub max_age: Option<String>,
    pub max_size: Option<String>,
    pub large_repo_threshold: Option<String>,
}

impl MirrorsCache {
    pub fn of(settings: &ServerSettings) -> Self {
        Self {
            dir: settings.mirrors_dir.clone(),
            max_age: settings.mirrors_max_age.clone(),
            max_size: settings.mirrors_max_size.clone(),
            large_repo_threshold: settings.mirrors_large_repo_threshold.clone(),
        }
    }

    fn check(&self) -> Result<(), SettingsError> {
        if let Some(age) = &self.max_age {
            parse_age(age).map_err(SettingsError::CacheLimit)?;
        }
        for size in [&self.max_size, &self.large_repo_threshold].into_iter().flatten() {
            parse_size(size).map_err(SettingsError::CacheLimit)?;
        }
        Ok(())
    }

    /// # Errors
    ///
    /// [`SettingsError::CacheLimit`].
    pub fn apply(self, current: ServerSettings) -> Result<ServerSettings, Refused> {
        let check = self.check();
        let settings = ServerSettings {
            mirrors_dir: self.dir,
            mirrors_max_age: self.max_age,
            mirrors_max_size: self.max_size,
            mirrors_large_repo_threshold: self.large_repo_threshold,
            ..current
        };
        checked(settings, check)
    }
}

/// The hosts a mirror may reach besides the forges this build has a client for.
pub struct ExternalMirrorHosts(Vec<String>);

impl ExternalMirrorHosts {
    /// Host patterns out of a list separated by line breaks or commas.
    /// Lowercased, because a host comparison that depends on how it was typed
    /// isn't a comparison.
    pub fn parse(list: &str) -> Self {
        Self(
            list.split(['\n', ','])
                .map(|entry| entry.trim().to_ascii_lowercase())
                .filter(|entry| !entry.is_empty())
                .collect(),
        )
    }

    /// Checked on saving and not only by the mirrors' own host check, where a
    /// typo would show up at the next sync as a host that isn't allowed.
    ///
    /// # Errors
    ///
    /// [`SettingsError::MirrorHost`].
    pub fn apply(self, current: ServerSettings) -> Result<ServerSettings, Refused> {
        let check = match self.0.iter().find(|host| !is_host_pattern(host)) {
            Some(host) => Err(SettingsError::MirrorHost(host.clone())),
            None => Ok(()),
        };
        let settings = ServerSettings {
            mirror_extra_hosts: self.0,
            ..current
        };
        checked(settings, check)
    }
}

/// A host name, or a `*.` prefix followed by one, optionally behind `http://`
/// (which also allows plain http, see
/// `gitquarry_mirror_external::validate::check_host_allowed`). ASCII only: an
/// IDN typed in unicode can't be compared safely against what a URL carries,
/// so it has to be given in punycode.
fn is_host_pattern(pattern: &str) -> bool {
    let pattern = pattern.strip_prefix("http://").unwrap_or(pattern);
    let host = pattern.strip_prefix("*.").unwrap_or(pattern);
    !host.is_empty()
        && host != "."
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
}

/// Sign-in through an OpenID Connect provider.
pub struct Oidc {
    pub issuer_url: Option<String>,
    pub client_id: Option<String>,
    /// `None` keeps the stored one, which no caller gets to see, unless the
    /// other three are cleared: that turns OIDC off and forgets it too.
    pub client_secret: Option<String>,
    pub redirect_base_url: Option<String>,
}

impl Oidc {
    /// The stored section, its secret left out.
    pub fn of(settings: &ServerSettings) -> Self {
        Self {
            issuer_url: settings.oidc_issuer_url.clone(),
            client_id: settings.oidc_client_id.clone(),
            client_secret: None,
            redirect_base_url: settings.oidc_redirect_base_url.clone(),
        }
    }

    /// Holds the four fields to the rule `gitquarry_auth_crypto::oidc::discover`
    /// enforces at startup.
    ///
    /// # Errors
    ///
    /// [`SettingsError::OidcIncomplete`].
    pub fn apply(self, current: ServerSettings) -> Result<ServerSettings, Refused> {
        let configured = self.issuer_url.is_some() || self.client_id.is_some() || self.redirect_base_url.is_some();
        let client_secret = match self.client_secret {
            None if configured => current.oidc_client_secret.clone(),
            given => given,
        };
        let settings = ServerSettings {
            oidc_issuer_url: self.issuer_url,
            oidc_client_id: self.client_id,
            oidc_client_secret: client_secret,
            oidc_redirect_base_url: self.redirect_base_url,
            ..current
        };
        let set = [
            &settings.oidc_issuer_url,
            &settings.oidc_client_id,
            &settings.oidc_client_secret,
            &settings.oidc_redirect_base_url,
        ]
        .into_iter()
        .flatten()
        .count();
        let check = match set {
            0 | 4 => Ok(()),
            _ => Err(SettingsError::OidcIncomplete),
        };
        checked(settings, check)
    }
}

/// Where backups go, when, what is in them and how long they are kept. A
/// limit that is `None` has the default its field in [`ServerSettings`] gives.
pub struct Backup {
    pub dest: Option<String>,
    pub enabled: bool,
    pub interval: Option<String>,
    pub snapshot: bool,
    pub snapshot_blobs: bool,
    pub classes: Selection,
    pub keep: Option<u32>,
    pub audit_keep_months: Option<u32>,
    pub delete_grace_days: Option<u32>,
    pub concurrency: Option<u32>,
}

impl Backup {
    pub fn of(settings: &ServerSettings) -> Self {
        Self {
            dest: settings.backup_dest.clone(),
            enabled: settings.backup_enabled,
            interval: settings.backup_interval.clone(),
            snapshot: settings.backup_snapshot.unwrap_or(true),
            snapshot_blobs: settings.backup_snapshot_blobs.unwrap_or(false),
            classes: Selection::from_settings(settings),
            keep: settings.backup_keep,
            audit_keep_months: settings.backup_audit_keep_months,
            delete_grace_days: settings.backup_delete_grace_days,
            concurrency: settings.backup_concurrency,
        }
    }

    fn check(&self, config_path: &Path, bucket: &str) -> Result<(), SettingsError> {
        if let Some(dest) = &self.dest {
            Dest::parse(dest)
                .and_then(|dest| dest.validate_against(&Config::load_from(config_path)?, bucket))
                .map_err(SettingsError::BackupDestination)?;
        }
        if let Some(interval) = &self.interval {
            parse_age(interval).map_err(SettingsError::BackupInterval)?;
        }
        Ok(())
    }

    /// Checks everything that needs no network, so a typo is refused now
    /// instead of leaving a schedule that never works. `config_path` is read
    /// again for the buckets a destination may name; `bucket` is the one being
    /// served.
    ///
    /// # Errors
    ///
    /// [`SettingsError::BackupDestination`], also when the config can't be
    /// read; [`SettingsError::BackupInterval`].
    pub fn apply(self, current: ServerSettings, config_path: &Path, bucket: &str) -> Result<ServerSettings, Refused> {
        let check = self.check(config_path, bucket);
        let settings = ServerSettings {
            backup_dest: self.dest,
            backup_enabled: self.enabled,
            backup_interval: self.interval,
            backup_snapshot: Some(self.snapshot),
            backup_snapshot_blobs: Some(self.snapshot_blobs),
            backup_include_git: Some(self.classes.git),
            backup_include_lfs: Some(self.classes.lfs),
            backup_include_releases: Some(self.classes.releases),
            backup_include_avatars: Some(self.classes.avatars),
            backup_include_entities: Some(self.classes.entities),
            backup_include_audit: Some(self.classes.audit),
            backup_include_derived: Some(self.classes.derived),
            backup_keep: self.keep,
            backup_audit_keep_months: self.audit_keep_months,
            backup_delete_grace_days: self.delete_grace_days,
            backup_concurrency: self.concurrency,
            ..current
        };
        checked(settings, check)
    }
}
