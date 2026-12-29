//! The six `/_settings/<section>` pages: their shared sidebar shell, the
//! async target each form swaps, and the admin gate in front of all of them.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_test_support::PASSWORD;

const SECTIONS: [(&str, &str, &str); 6] = [
    ("footer", "/_settings/footer", "footer"),
    ("network", "/_settings/network", "network"),
    ("mirrors-cache", "/_settings/mirrors-cache", "mirrors cache"),
    ("external-mirrors", "/_settings/external-mirrors", "external mirrors"),
    ("oidc", "/_settings/oidc", "OIDC login"),
    ("backup", "/_settings/backup", "backup"),
];

/// Each section wraps a `#<section>-body` div, which is what its form's
/// `data-async-target` points at (the flash banner sits outside the form,
/// so the default "target is the form itself" wouldn't refresh it).
/// Without either, a submit silently goes back to a full-page POST and
/// brings back the "confirm resubmission" dialog on F5.
#[tokio::test]
async fn each_section_wraps_the_flash_and_form_in_one_async_target() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    for (id, action, _) in SECTIONS {
        let page = gq.get(action, Some(&root)).await;
        assert_eq!(page.status, StatusCode::OK, "{id}");
        let html = &page.body;
        assert!(html.contains(&format!(r#"<div id="{id}-body">"#)), "{id}: {html}");
        // `oidc` alone carries `data-confirm`: a bad value there can break
        // login for everyone, unlike the other sections.
        let form = if id == "oidc" {
            format!(
                r##"<form method="post" action="{action}" data-async data-async-target="#{id}-body" data-confirm="save OIDC config? a bad value can break login for everyone until fixed directly in the bucket.">"##
            )
        } else {
            format!(r##"<form method="post" action="{action}" data-async data-async-target="#{id}-body">"##)
        };
        assert!(html.contains(&form), "{id}: missing {form:?} in {html}");
    }
}

/// Regression: every `/_settings/<section>` page is wrapped in the same
/// `.settings-layout`/`.settings-sidebar`/`.settings-content` shell the
/// account and repo settings pages use.
#[tokio::test]
async fn settings_page_uses_the_standard_sidebar_layout() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get("/_settings/network", Some(&root)).await.body;
    assert!(html.contains(r#"<div class="settings-layout">"#), "{html}");
    assert!(html.contains(r#"<nav class="settings-sidebar""#), "{html}");
    assert!(html.contains(r#"<div class="settings-content">"#), "{html}");
    for (id, href, label) in SECTIONS {
        assert!(
            html.contains(&format!(r#"<a href="{href}">{label}</a>"#))
                || html.contains(&format!(
                    r#"<a class="active" aria-current="page" href="{href}">{label}</a>"#
                )),
            "missing sidebar link to {id:?} in {html}"
        );
    }
}

/// Without this an admin has no visual cue for which page they're on
/// beyond the URL bar.
#[tokio::test]
async fn active_section_is_marked_in_the_sidebar() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let html = gq.get("/_settings/oidc", Some(&root)).await.body;
    assert!(
        html.contains(r#"<a class="active" aria-current="page" href="/_settings/oidc">OIDC login</a>"#),
        "{html}"
    );
}

#[tokio::test]
async fn an_anonymous_visit_is_sent_to_login_and_back() {
    let gq = Instance::new().await;
    for (id, action, _) in SECTIONS {
        let page = gq.get(action, None).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{id}");
        assert_eq!(page.location(), format!("/_login?return_to={action}"), "{id}");
    }
}

#[tokio::test]
async fn a_non_admin_is_refused_every_section() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    for (id, action, _) in SECTIONS {
        assert_eq!(gq.get(action, Some(&alice)).await.status, StatusCode::FORBIDDEN, "{id}");
        let post = gq.post(action, &alice, &[("source_link", "alice/x")]).await;
        assert_eq!(post.status, StatusCode::FORBIDDEN, "{id}");
    }
}

#[tokio::test]
async fn a_save_without_the_sessions_csrf_token_changes_nothing() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    for csrf in ["", "not-the-token"] {
        let forged = Session {
            cookie: root.cookie.clone(),
            csrf: csrf.to_string(),
        };
        let page = gq
            .post("/_settings/footer", &forged, &[("source_link", "root/site")])
            .await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "csrf {csrf:?}");
    }
    let (settings, _) = gitquarry_core::storage::settings::get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher)
        .await
        .unwrap();
    assert!(settings.source_link.is_none());
}

/// An `http://` entry is how an admin allows plain http to a host, so the
/// form keeps it as typed; anything else in front of a host is still refused.
#[tokio::test]
async fn an_external_mirror_host_may_be_marked_for_plain_http() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .post(
            "/_settings/external-mirrors",
            &root,
            &[("mirror_extra_hosts", "gitea.lan\nhttp://*.internal.test")],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let (settings, _) = gitquarry_core::storage::settings::get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher)
        .await
        .unwrap();
    assert_eq!(settings.mirror_extra_hosts, ["gitea.lan", "http://*.internal.test"]);

    let page = gq
        .post(
            "/_settings/external-mirrors",
            &root,
            &[("mirror_extra_hosts", "ftp://gitea.lan")],
        )
        .await;
    assert!(page.body.contains("invalid mirror host"), "{}", page.body);
    let (settings, _) = gitquarry_core::storage::settings::get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher)
        .await
        .unwrap();
    assert_eq!(settings.mirror_extra_hosts, ["gitea.lan", "http://*.internal.test"]);
}

/// A refused save shows why, in the reader's language, and gives the form back
/// as it was filled in, with nothing stored.
#[tokio::test]
async fn a_refused_section_says_why_and_keeps_what_was_typed() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    for (section, fields, why) in [
        (
            "network",
            &[("web_bind", "127.0.0.1:81"), ("public_url", "http://git.example.com")][..],
            "the public URL must be https://",
        ),
        (
            "mirrors-cache",
            &[("mirrors_dir", "/var/typed"), ("mirrors_max_age", "soon")],
            "soon",
        ),
        ("mirrors-cache", &[("mirrors_large_repo_threshold", "huge")], "huge"),
        (
            "oidc",
            &[("oidc_issuer_url", "https://idp.typed.example")],
            "OIDC: the 4 fields",
        ),
    ] {
        let page = gq.post(&format!("/_settings/{section}"), &root, fields).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains(why), "{section}: {}", page.body);
        for (name, typed) in fields {
            let kept = format!(r#"name="{name}" value="{typed}""#);
            assert!(page.body.contains(&kept), "{section}: no {kept} in {}", page.body);
        }
    }
    let (_, etag) = gitquarry_core::storage::settings::get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher)
        .await
        .unwrap();
    assert_eq!(etag, None, "a refused section was stored");
}

/// The page never shows the secret, so a blank field means "as it is", and
/// clearing the other three turns OIDC off with its secret.
#[tokio::test]
async fn a_blank_oidc_secret_is_kept_until_oidc_is_cleared() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let stored = || async {
        gitquarry_core::storage::settings::get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher)
            .await
            .unwrap()
            .0
    };
    let fields = |id, secret| {
        [
            ("oidc_issuer_url", "https://idp.example.com"),
            ("oidc_client_id", id),
            ("oidc_client_secret", secret),
            ("oidc_redirect_base_url", "https://git.example.com"),
            ("reauth", PASSWORD),
        ]
    };
    gq.post("/_settings/oidc", &root, &fields("one", "top-secret")).await;
    let page = gq.post("/_settings/oidc", &root, &fields("two", "")).await;
    assert!(!page.body.contains("top-secret"), "{}", page.body);
    let settings = stored().await;
    assert_eq!(settings.oidc_client_id.as_deref(), Some("two"));
    assert_eq!(settings.oidc_client_secret.as_deref(), Some("top-secret"));
    gq.post("/_settings/oidc", &root, &[("reauth", PASSWORD)]).await;
    assert_eq!(stored().await.oidc_client_secret, None);
}

/// The same entry `gitquarry settings` writes: the section and the fields that
/// changed, never a value, since one of them is a secret.
#[tokio::test]
async fn a_save_is_audited_with_the_names_of_what_changed() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let oidc = [
        ("oidc_issuer_url", "https://idp.example.com"),
        ("oidc_client_id", "gitquarry"),
        ("oidc_client_secret", "top-secret"),
        ("oidc_redirect_base_url", "https://git.example.com"),
        ("reauth", PASSWORD),
    ];
    for (section, fields) in [
        ("footer", &[("source_link", "root/site")][..]),
        ("network", &[("web_bind", "127.0.0.1:81")]),
        // Neither a save that changes nothing nor a refused one is a change.
        ("network", &[("web_bind", "127.0.0.1:81")]),
        ("network", &[("public_url", "http://git.example.com")]),
        ("mirrors-cache", &[("mirrors_max_age", "7d")]),
        ("external-mirrors", &[("mirror_extra_hosts", "gitea.lan")]),
        ("oidc", &oidc),
        (
            "backup",
            &[
                ("snapshot", "1"),
                ("class_git", "1"),
                ("class_lfs", "1"),
                ("class_releases", "1"),
                ("class_avatars", "1"),
                ("class_entities", "1"),
                ("class_audit", "1"),
                ("keep", "3"),
                ("reauth", PASSWORD),
            ],
        ),
    ] {
        let page = gq.post(&format!("/_settings/{section}"), &root, fields).await;
        assert_eq!(page.status, StatusCode::OK, "{section}");
    }

    let mut entries = gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap();
    entries.reverse();
    let found: Vec<_> = entries
        .iter()
        .map(|entry| (entry.action.as_str(), entry.detail.as_deref().unwrap_or_default()))
        .collect();
    assert_eq!(
        found[..5],
        [
            ("settings.footer", "source_link"),
            ("settings.network", "web_bind"),
            ("settings.mirrors_cache", "mirrors_max_age"),
            ("settings.external_mirrors", "mirror_extra_hosts"),
            (
                "settings.oidc",
                "oidc_client_id oidc_client_secret oidc_issuer_url oidc_redirect_base_url"
            ),
        ]
    );
    assert_eq!(found.len(), 6, "{found:?}");
    assert_eq!(found[5].0, "settings.backup");
    assert!(found[5].1.contains("backup_keep"), "{found:?}");
    assert!(
        entries
            .iter()
            .all(|entry| entry.actor == "root" && entry.target == gq.ctx.bucket)
    );
}

/// A sync reads the hosts from the bucket each time, and so does the backup
/// schedule with its own; the other sections are read once, at startup.
#[tokio::test]
async fn only_a_section_read_at_startup_asks_for_a_restart() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let spanish = Session {
        cookie: format!("{}; locale=es", root.cookie),
        csrf: root.csrf.clone(),
    };
    for (id, action, _) in SECTIONS {
        let live = matches!(id, "external-mirrors" | "backup");
        let html = gq.get(action, Some(&root)).await.body;
        assert_eq!(html.contains("only applies on (re)start"), !live, "{id}");
        assert_eq!(html.contains("without a restart"), live, "{id}");
        let html = gq.get(action, Some(&spanish)).await.body;
        assert_eq!(html.contains("solo aplica al (re)iniciar"), !live, "{id}");
        assert_eq!(html.contains("sin reiniciar"), live, "{id}");
    }

    let hosts = [("mirror_extra_hosts", "gitea.lan")];
    let page = gq.post("/_settings/external-mirrors", &root, &hosts).await;
    assert!(page.body.contains("saved to the bucket."), "{}", page.body);
    assert!(!page.body.contains("Restart the server"), "{}", page.body);
    let page = gq.post("/_settings/external-mirrors", &spanish, &hosts).await;
    assert!(page.body.contains("guardado en el bucket."), "{}", page.body);
}

/// The success notices stayed in English whatever the reader's language
/// (#974).
#[tokio::test]
async fn a_saved_section_says_so_in_the_readers_language() {
    let gq = Instance::new().await;
    let mut root = gq.login("root").await;
    root.cookie.push_str("; locale=es");
    for (path, notice) in [
        (
            "/_settings/footer",
            "guardado en el bucket. Reinicia el servidor para aplicarlo.",
        ),
        ("/_settings/backup", "guardado en el bucket."),
    ] {
        let page = gq.post(path, &root, &[("reauth", PASSWORD)]).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        assert!(page.body.contains(notice), "{path}: {}", page.body);
        assert!(!page.body.contains("saved to the bucket"), "{path}: {}", page.body);
    }
}
