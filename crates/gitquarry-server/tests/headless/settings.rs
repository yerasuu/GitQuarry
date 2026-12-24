//! `gitquarry settings`: every section of `/_settings` without opening it.

use crate::instance::Instance;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_core::storage::settings::get_settings;

async fn stored(instance: &Instance) -> ServerSettings {
    let ctx = instance.ctx().await;
    get_settings(ctx.backend().as_ref(), &ctx.cipher).await.unwrap().0
}

fn initialised(dir: &std::path::Path) -> Instance {
    let instance = Instance::new(dir, "");
    instance.ok(&["init"], "");
    instance
}

/// The lines of `settings show` as name and value.
fn shown(instance: &Instance) -> std::collections::BTreeMap<String, String> {
    let text = instance.ok(&["settings", "show"], "");
    text.lines()
        .map(|line| line.split_once('\t').unwrap())
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[tokio::test]
async fn each_section_changes_only_what_it_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let instance = initialised(dir.path());
    let set = |args: &[&str]| {
        let mut all = vec!["settings"];
        all.extend_from_slice(args);
        instance.ok(&all, "")
    };

    assert_eq!(
        set(&[
            "network",
            "--web-bind",
            "0.0.0.0:80",
            "--public-url",
            "https://git.example.com"
        ]),
        "saved, restart the server to apply\n"
    );
    set(&["network", "--ssh-bind", "0.0.0.0:22"]);
    set(&["footer", "--source-link", "team/source"]);
    set(&["mirrors-cache", "--max-age", "3d", "--max-size", "10G"]);
    let hosts = set(&["external-mirrors", "--hosts", "Git.Example.org,*.lan"]);
    assert_eq!(hosts, "saved, in force now\n");
    set(&[
        "backup",
        "--dest",
        "self",
        "--enabled",
        "on",
        "--keep",
        "7",
        "--classes",
        "git,entities",
    ]);
    set(&["backup", "--interval", "12h"]);

    let settings = stored(&instance).await;
    assert_eq!(settings.web_bind.as_deref(), Some("0.0.0.0:80"));
    assert_eq!(settings.ssh_bind.as_deref(), Some("0.0.0.0:22"));
    assert_eq!(settings.public_url.as_deref(), Some("https://git.example.com"));
    assert_eq!(settings.source_link.as_deref(), Some("team/source"));
    assert_eq!(settings.mirrors_max_age.as_deref(), Some("3d"));
    assert_eq!(settings.mirror_extra_hosts, ["git.example.org", "*.lan"]);
    assert!(settings.backup_enabled);
    assert_eq!(
        (settings.backup_dest.as_deref(), settings.backup_keep),
        (Some("self"), Some(7))
    );
    assert_eq!(settings.backup_interval.as_deref(), Some("12h"));
    assert_eq!(
        (settings.backup_include_git, settings.backup_include_lfs),
        (Some(true), Some(false))
    );

    let show = shown(&instance);
    assert_eq!(show["network.ssh-bind"], "0.0.0.0:22");
    assert_eq!(show["backup.classes"], "git,entities");
    assert_eq!(show["mirrors-cache.dir"], "-");

    set(&["network", "--public-url", ""]);
    assert_eq!(stored(&instance).await.public_url, None);
    assert_eq!(set(&["network", "--public-url", ""]), "nothing to change\n");

    let ctx = instance.ctx().await;
    let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    let hosts = entries
        .iter()
        .find(|e| e.action == "settings.external_mirrors")
        .unwrap();
    assert_eq!((hosts.actor.as_str(), hosts.target.as_str()), ("operator", "main"));
    assert_eq!(hosts.detail.as_deref(), Some("mirror_extra_hosts"));
}

#[tokio::test]
async fn the_oidc_secret_is_read_kept_and_never_shown() {
    let dir = tempfile::tempdir().unwrap();
    let instance = initialised(dir.path());
    let oidc = |rest: &[&str]| {
        let mut args = vec!["settings", "oidc"];
        args.extend_from_slice(rest);
        args.into_iter().map(str::to_string).collect::<Vec<_>>()
    };
    let refused = |rest: &[&str], stdin: &str| {
        let args = oidc(rest);
        instance.refused(&args.iter().map(String::as_str).collect::<Vec<_>>(), stdin)
    };
    let ok = |rest: &[&str], stdin: &str| {
        let args = oidc(rest);
        instance.ok(&args.iter().map(String::as_str).collect::<Vec<_>>(), stdin)
    };
    let provider = [
        "--issuer-url",
        "https://idp.example.com",
        "--client-id",
        "one",
        "--redirect-base-url",
        "https://git.example.com",
    ];

    let error = refused(&provider, "");
    assert!(error.contains("the 4 fields"), "{error}");
    for args in [
        &["--client-secret", "s3cret"][..],
        &["--client-secret=s3cret"],
        &["s3cret"],
    ] {
        let error = refused(args, "");
        assert!(!error.contains("s3cret"), "{error}");
    }

    let with_secret: Vec<&str> = provider.iter().copied().chain(["--ask-client-secret"]).collect();
    ok(&with_secret, "s3cret\n");
    ok(&["--client-id", "two"], "");
    let settings = stored(&instance).await;
    assert_eq!(settings.oidc_client_id.as_deref(), Some("two"));
    assert_eq!(settings.oidc_client_secret.as_deref(), Some("s3cret"));
    assert_eq!(shown(&instance)["oidc.client-secret"], "set, not shown");

    let file = dir.path().join("secret");
    std::fs::write(&file, "rotated\n").unwrap();
    ok(&["--client-secret-file", &file.to_string_lossy()], "");
    assert_eq!(stored(&instance).await.oidc_client_secret.as_deref(), Some("rotated"));
    ok(&["--off"], "");
    assert_eq!(stored(&instance).await.oidc_client_secret, None);
    assert_eq!(shown(&instance)["oidc.client-secret"], "-");

    let ctx = instance.ctx().await;
    let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    assert_eq!(entries.iter().filter(|e| e.action == "settings.oidc").count(), 4);
    for entry in entries {
        let detail = format!("{:?}", entry.detail);
        assert!(!detail.contains("s3cret") && !detail.contains("rotated"), "{detail}");
    }
}

#[tokio::test]
async fn settings_refuse_what_the_pages_would_and_store_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let instance = initialised(dir.path());
    for (args, why) in [
        (&["network", "--public-url", "http://git.example.com"][..], "https://"),
        (&["mirrors-cache", "--max-age", "soon"], "soon"),
        (&["external-mirrors", "--hosts", "ftp://x"], "invalid mirror host"),
        (&["backup", "--dest", "bucket:main"], "already serving"),
        (&["backup", "--interval", "often"], "interval"),
        (&["backup", "--keep", "many"], "not a number"),
        (&["backup", "--classes", "git,all"], "no class of a backup"),
        (&["backup", "--enabled", "yes"], "neither on nor off"),
        (&["network", "--keep", "1"], "unexpected argument: --keep"),
        (&["footer"], "--source-link is required"),
        (&["themes"], "unknown subcommand"),
    ] {
        let mut all = vec!["settings"];
        all.extend_from_slice(args);
        let error = instance.refused(&all, "");
        assert!(error.contains(why), "{args:?}: {error}");
    }
    let ctx = instance.ctx().await;
    let (_, etag) = get_settings(ctx.backend().as_ref(), &ctx.cipher).await.unwrap();
    assert_eq!(etag, None);
}
