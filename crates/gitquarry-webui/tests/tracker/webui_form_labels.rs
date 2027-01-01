#![cfg(feature = "tracker")]
//! Every `<label>` the server renders names one control: it either wraps it
//! or points at it with a `for` that matches exactly one `id`.

use axum::http::StatusCode;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user as domain_user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request::{self, NewMergeRequest};
use gitquarry_core::storage;
use gitquarry_core::storage::remote::ReleaseMeta;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{PASSWORD, Session, git, post_form, tracker_fixture, user};
use gitquarry_tracker::domain::{board, issue, milestone};
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::Viewer;
use std::collections::HashMap;
use std::sync::Arc;

/// What is wrong with the labels and ids of `html`.
fn defects(html: &str) -> Vec<String> {
    let mut ids = HashMap::<&str, usize>::new();
    for id in html.split(" id=\"").skip(1).filter_map(|rest| rest.split('"').next()) {
        *ids.entry(id).or_default() += 1;
    }
    let mut found: Vec<String> = ids
        .iter()
        .filter(|&(_, &times)| times > 1)
        .map(|(id, times)| format!("id {id} appears {times} times"))
        .collect();
    for (at, _) in html.match_indices("<label") {
        let label = &html[at..];
        let label = &label[..label.find("</label>").expect("unclosed label")];
        let open = &label[..=label.find('>').expect("unclosed label tag")];
        let associated = match open.split_once(" for=\"") {
            Some((_, rest)) => ids.get(rest.split('"').next().unwrap_or_default()) == Some(&1),
            None => {
                label.contains("<select")
                    || label.contains("<textarea")
                    || label
                        .split("<input")
                        .skip(1)
                        .any(|input| !input.split('>').next().unwrap_or_default().contains("type=\"hidden\""))
            }
        };
        if !associated {
            found.push(format!("label without a control: {label}"));
        }
    }
    found
}

async fn saved(app: &axum::Router, session: &Session, path: &str, fields: &[(&str, &str)]) {
    let page = session.post(app, path, fields).await;
    let refusal = page
        .body
        .split_once("flash-err")
        .map(|(_, rest)| rest.chars().take(200).collect::<String>());
    assert!(
        (page.status.is_success() || page.status.is_redirection()) && refusal.is_none(),
        "{path} {fields:?}: {} {refusal:?}",
        page.status
    );
}

#[tokio::test]
async fn every_label_on_every_page_names_one_control() {
    let f = tracker_fixture(&[("f.txt", "hello\n")]).await;
    let ctx = Arc::clone(&f.ctx);
    user(&ctx, "root", true).await;
    user(&ctx, "alice", false).await;
    // Some forms (releases, tags) want a role on the repository, admin or not.
    let _ = domain_user::set_repo_perm(&ctx, "root", "team/proj", Some(Permission::Owner), Locale::En)
        .await
        .unwrap();

    git(f.work.path(), &["tag", "v1"]).await;
    git(f.work.path(), &["checkout", "--quiet", "-b", "feature"]).await;
    f.work.commit(&[("f.txt", "hello\nworld\n")], "add world").await;
    f.work.push(&f.repo, "refs/heads/main").await;
    let new = NewMergeRequest {
        source_repo: &f.repo.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add world",
        description: "d",
        author: "alice",
    };
    merge_request::create(&ctx, &f.repo, new, Locale::En).await.unwrap();
    let release = ReleaseMeta {
        tag: "v1".to_string(),
        title: "First".to_string(),
        notes: "notes".to_string(),
        assets: Vec::new(),
        created_at: "2024-01-01T00:00:00Z".to_string(),
        created_by: "root".to_string(),
        is_prerelease: false,
        is_draft: false,
        updated_at: None,
    };
    let _ = f.repo.remote.put_release(&release, None).await.unwrap();

    milestone::create(&f.tracker, &f.target, "v1.0", "first", "2026-12-01", "")
        .await
        .unwrap();
    issue::create(&f.tracker, &f.target, "Plan", "body", "root")
        .await
        .unwrap();
    board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::Note("n".into()),
        "root",
        Locale::En,
    )
    .await
    .unwrap();

    // The passkey forms are only drawn once there is a public URL to tie them to.
    let (mut settings, etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.public_url = Some("https://git.example.com".to_string());
    let _ = storage::settings::put_settings(ctx.backend().as_ref(), &settings, etag.as_deref(), &ctx.cipher)
        .await
        .unwrap();

    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let root = Session::login(&app, "root").await;

    // Two of each, so that a form repeated per entry shows up as repeated ids.
    for name in ["one", "two"] {
        let remote = format!("https://github.com/acme/{name}.git");
        let hook = format!("https://93.184.216.34/{name}");
        for fields in [
            vec![
                ("conf_action", "add_mirror"),
                ("remote_url", &remote),
                ("token", "t"),
                ("label", name),
            ],
            vec![
                ("conf_action", "add_publish_mirror"),
                ("remote_url", &remote),
                ("label", name),
                ("publish_mode", "allowlist"),
                ("publish_include", "src/**"),
                ("publish_branches", "main"),
            ],
            vec![
                ("conf_action", "add_webhook"),
                ("webhook_url", &hook),
                ("webhook_push", "1"),
            ],
        ] {
            let mut fields = fields;
            fields.push(("reauth", PASSWORD));
            saved(&app, &root, "/team/proj", &fields).await;
        }
        let token = [
            ("pat_action", "create"),
            ("label", name),
            ("scopes", "team/proj:reporter"),
            ("reauth", PASSWORD),
        ];
        saved(&app, &root, "/_account/pat", &token).await;
    }

    let repo_views = [
        "",
        "view=refs",
        "view=releases",
        "view=release&tag=v1",
        "view=merges",
        "view=merge&number=1",
        "view=new_merge",
        "view=issues",
        "view=issue&number=1",
        "view=issue&number=1&edit=1",
        "view=new_issue",
        "view=milestones",
        "view=milestone&number=1",
        "view=board",
        "view=settings",
        "view=settings_default_branch",
        "view=settings_protected_branches",
        "view=settings_protected_tags",
        "view=settings_signed_commits",
        "view=settings_topics",
        "view=settings_reviewers",
        "view=settings_labels",
        "view=settings_workflow",
        "view=settings_issue_fields",
        "view=settings_lfs",
        "view=settings_permissions",
        "view=settings_mirrors",
        "view=settings_publish",
        "view=settings_webhooks",
        "view=settings_move",
        "view=settings_danger_zone",
    ];
    let other = [
        "/",
        "/_new",
        "/_search",
        "/_users",
        "/_groups",
        "/_settings/footer",
        "/_settings/network",
        "/_settings/mirrors-cache",
        "/_settings/external-mirrors",
        "/_settings/oidc",
        "/_settings/backup",
        "/_account/security",
        "/_account/keys",
        "/_account/pat",
        "/_account/favorites",
        "/_account/appearance",
        "/_account/profile",
        "/_profile/root",
    ];
    let tokens = root.get(&app, "/_account/pat").await.body;
    let token = tokens
        .split("?edit=")
        .nth(1)
        .and_then(|rest| rest.split('#').next())
        .expect("no token to edit");
    let paths = repo_views
        .iter()
        .map(|view| format!("/team/proj?{view}"))
        .chain(other.iter().map(|path| path.to_string()))
        .chain([format!("/_account/pat?edit={token}")]);

    let mut found = Vec::new();
    for path in paths {
        let page = root.get(&app, &path).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        found.extend(defects(&page.body).into_iter().map(|d| format!("{path}: {d}")));
    }

    // The pages before a session: signing in, and the second factor.
    let (account, etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let mut account = account.unwrap();
    account.totp_secret = Some(gitquarry_auth_crypto::totp::generate_secret());
    account.totp_enabled = true;
    let _ = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &account, etag.as_deref())
        .await
        .unwrap();
    let form = Session::get_as(&app, "/_login", None).await;
    found.extend(defects(&form.body).into_iter().map(|d| format!("/_login: {d}")));
    let csrf = form.csrf();
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", "alice"),
        ("password", PASSWORD),
        ("return_to", "/"),
    ];
    let pending = post_form(&app, "/_login", Some(&form.cookie("login-csrf")), &fields)
        .await
        .cookie("pending-totp");
    let second = Session::get_as(&app, "/_login_totp", Some(&pending)).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    found.extend(defects(&second.body).into_iter().map(|d| format!("/_login_totp: {d}")));

    assert!(found.is_empty(), "{}", found.join("\n"));
}
