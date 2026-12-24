//! What each section of the instance's settings accepts, and that changing one
//! leaves the others alone.

use gitquarry_core::domain::server_settings::{
    Backup, ExternalMirrorHosts, MirrorsCache, Network, Oidc, Refused, SettingsError,
};
use gitquarry_core::storage::entities::ServerSettings;
use std::path::Path;

fn text(value: &str) -> Option<String> {
    Some(value.to_string())
}

/// Every section filled in.
fn stored() -> ServerSettings {
    ServerSettings {
        web_bind: text("0.0.0.0:8080"),
        ssh_bind: text("0.0.0.0:2222"),
        public_url: text("https://git.example.com"),
        mirrors_dir: text("/var/mirrors"),
        mirrors_max_age: text("7d"),
        mirrors_max_size: text("10G"),
        mirrors_large_repo_threshold: text("1G"),
        mirror_extra_hosts: vec!["git.example.org".to_string()],
        oidc_issuer_url: text("https://idp.example.com"),
        oidc_client_id: text("gitquarry"),
        oidc_client_secret: text("stored-secret"),
        oidc_redirect_base_url: text("https://git.example.com"),
        backup_dest: text("self"),
        backup_enabled: true,
        backup_interval: text("1d"),
        backup_keep: Some(7),
        source_link: text("team/source"),
        ..ServerSettings::default()
    }
}

fn json(settings: &ServerSettings) -> serde_json::Value {
    serde_json::to_value(settings).unwrap()
}

/// The fields whose value differs from [`stored`]'s.
fn changed(settings: &ServerSettings) -> Vec<String> {
    let (before, after) = (json(&stored()), json(settings));
    let mut names: Vec<String> = after
        .as_object()
        .unwrap()
        .iter()
        .filter(|(name, value)| before.get(name.as_str()) != Some(value))
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names
}

#[test]
fn network_changes_only_its_fields_and_needs_a_usable_public_url() {
    let change = Network {
        web_bind: text("127.0.0.1:80"),
        ..Network::of(&stored())
    };
    assert_eq!(changed(&change.apply(stored()).unwrap()), ["web_bind"]);

    for url in ["http://git.example.com", "https://192.0.2.1", "git.example.com"] {
        let change = Network {
            public_url: text(url),
            ..Network::of(&stored())
        };
        let refused = change.apply(stored()).unwrap_err();
        assert!(matches!(refused.error, SettingsError::PublicUrl), "{url}");
        assert_eq!(refused.unsaved.public_url.as_deref(), Some(url));
    }
    let cleared = Network {
        public_url: None,
        ..Network::of(&stored())
    };
    assert_eq!(cleared.apply(stored()).unwrap().public_url, None);
}

#[test]
fn mirrors_cache_limits_are_ages_and_sizes() {
    let change = MirrorsCache {
        max_age: text("30d"),
        ..MirrorsCache::of(&stored())
    };
    assert_eq!(changed(&change.apply(stored()).unwrap()), ["mirrors_max_age"]);

    let limit = |max_age: &str, max_size: &str, threshold: &str| {
        MirrorsCache {
            dir: None,
            max_age: text(max_age),
            max_size: text(max_size),
            large_repo_threshold: text(threshold),
        }
        .apply(stored())
    };
    for (age, size, threshold) in [("soon", "1G", "1G"), ("1d", "big", "1G"), ("1d", "1G", "big")] {
        let refused = limit(age, size, threshold).unwrap_err();
        assert!(matches!(refused.error, SettingsError::CacheLimit(_)), "{refused}");
    }
    assert!(limit("1d", "1G", "1G").is_ok());
}

#[test]
fn mirror_hosts_are_lowercased_patterns_out_of_lines_or_commas() {
    let settings = ExternalMirrorHosts::parse(" Git.Example.com,\n*.gitea.lan\n\nhttp://forge.lan ")
        .apply(stored())
        .unwrap();
    assert_eq!(changed(&settings), ["mirror_extra_hosts"]);
    assert_eq!(
        settings.mirror_extra_hosts,
        ["git.example.com", "*.gitea.lan", "http://forge.lan"]
    );
    for bad in ["https://git.example.com", "git.example.com/x", "*.", "ñandu.es", "."] {
        match ExternalMirrorHosts::parse(bad).apply(stored()) {
            Err(Refused {
                error: SettingsError::MirrorHost(host),
                ..
            }) => assert_eq!(host, bad),
            other => panic!("{bad}: {other:?}"),
        }
    }
    let none = ExternalMirrorHosts::parse("").apply(stored()).unwrap();
    assert!(none.mirror_extra_hosts.is_empty());
}

#[test]
fn an_oidc_secret_left_out_stays_until_oidc_is_turned_off() {
    assert!(Oidc::of(&stored()).client_secret.is_none());
    let change = Oidc {
        client_id: text("other"),
        ..Oidc::of(&stored())
    };
    let settings = change.apply(stored()).unwrap();
    assert_eq!(changed(&settings), ["oidc_client_id"]);
    assert_eq!(settings.oidc_client_secret.as_deref(), Some("stored-secret"));

    let off = Oidc {
        issuer_url: None,
        client_id: None,
        client_secret: None,
        redirect_base_url: None,
    };
    assert_eq!(off.apply(stored()).unwrap().oidc_client_secret, None);

    let incomplete = Oidc {
        issuer_url: None,
        ..Oidc::of(&stored())
    };
    let refused = incomplete.apply(stored()).unwrap_err();
    assert!(matches!(refused.error, SettingsError::OidcIncomplete));
    // An error is shown and logged; the secret it was refused with isn't.
    assert!(!refused.to_string().contains("stored-secret"));
    let first = Oidc {
        client_secret: None,
        ..Oidc::of(&stored())
    };
    assert!(first.apply(ServerSettings::default()).is_err());
}

#[test]
fn a_backup_is_refused_for_what_would_never_run() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        "[buckets.main]\ndriver = \"local\"\nbucket = \"/nowhere\"\npassphrase = \"pw\"\n",
    )
    .unwrap();
    let apply = |change: Backup| change.apply(stored(), &config, "main");
    let dest = |dest: &str| {
        apply(Backup {
            dest: text(dest),
            ..Backup::of(&stored())
        })
    };

    let mut change = Backup::of(&stored());
    change.keep = None;
    change.classes.lfs = false;
    let settings = apply(change).unwrap();
    assert_eq!(settings.backup_keep, None);
    assert_eq!(settings.backup_include_lfs, Some(false));
    assert_eq!(settings.backup_include_git, Some(true));
    assert_eq!(settings.backup_dest.as_deref(), Some("self"));
    assert_eq!(settings.oidc_client_secret.as_deref(), Some("stored-secret"));

    assert!(dest(&format!("path:{}", dir.path().display())).is_ok());
    let missing = format!("path:{}", dir.path().join("missing").display());
    for bad in ["bucket:main", "bucket:other", "elsewhere", &missing] {
        let refused = dest(bad).unwrap_err();
        assert!(matches!(refused.error, SettingsError::BackupDestination(_)), "{bad}");
    }
    let refused = Backup::of(&stored()).apply(stored(), Path::new("/nowhere/gitquarry.toml"), "main");
    assert!(matches!(
        refused.unwrap_err().error,
        SettingsError::BackupDestination(_)
    ));

    let refused = apply(Backup {
        interval: text("often"),
        ..Backup::of(&stored())
    })
    .unwrap_err();
    assert!(refused.to_string().starts_with("interval: "), "{refused}");
}
