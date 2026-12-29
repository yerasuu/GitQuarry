//! The webhooks tab (#366): a generated secret shows once, in the response
//! that created or rotated it, never cached and never again; audit entries
//! name the host only; `Owner` and `Maintainer` may manage it, nobody else,
//! and a private repo stays hidden from those who can't see it.

use crate::support::*;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::webhook;
use gitquarry_core::storage::audit::AuditEntry;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::webhooks::{Webhook, WebhookEvent};
use gitquarry_i18n::Locale;
use gitquarry_test_support::PASSWORD;

/// An IP literal, so saving it checks the address without a DNS lookup.
const URL: &str = "https://93.184.216.34/hooks/in?token=query-marker-366";
const OWN_SECRET: &str = "own-secret-marker-366-abcdefghij";

fn create_fields(url: &str) -> Vec<(&str, &str)> {
    vec![
        ("conf_action", "add_webhook"),
        ("reauth", PASSWORD),
        ("webhook_url", url),
        ("webhook_push", "1"),
    ]
}

/// The contents of every `<pre>` holding 64 hex digits: how the page shows
/// a generated secret.
fn shown_secrets(body: &str) -> Vec<String> {
    body.split("<pre>")
        .skip(1)
        .filter_map(|rest| rest.split("</pre>").next())
        .filter(|text| text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_string)
        .collect()
}

/// Every mention of `url` is the text of a closed `<details>`.
fn no_url_in_the_open(body: &str, url: &str) -> bool {
    let hidden = format!("<pre>{url}</pre></details>");
    !body.contains("<details open") && body.matches(url).count() == body.matches(&hidden).count()
}

async fn hooks(gq: &Instance) -> Vec<Webhook> {
    webhook::list(&gq.ctx, &gq.resolved().await.uid).await.unwrap()
}

/// The secret as stored, read through the cipher the way only storage can.
async fn stored_secret(gq: &Instance, hook: &Webhook) -> String {
    let uid = gq.resolved().await.uid;
    let (value, _) = s3db::Collection::new_owned(format!("repos/{uid}/webhooks"))
        .get::<serde_json::Value>(gq.ctx.backend().as_ref(), &gq.ctx.cipher, hook.id.as_str())
        .await
        .unwrap();
    value.unwrap()["secret"].as_str().unwrap().to_string()
}

async fn audited(gq: &Instance) -> Vec<AuditEntry> {
    gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.action.starts_with("webhook."))
        .collect()
}

fn no_store(page: &Page) -> bool {
    page.headers
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("no-store"))
}

async fn save_async(gq: &Instance, session: &Session, fields: &[(&str, &str)]) -> Page {
    let mut all = vec![("csrf", session.csrf.as_str())];
    all.extend_from_slice(fields);
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(&all)
        .finish();
    let request = Request::post(format!("/{REPO}"))
        .header(header::COOKIE, &session.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(Body::from(body))
        .unwrap();
    gitquarry_test_support::send(&gq.app, request).await
}

#[tokio::test]
async fn a_generated_secret_shows_once_uncached_and_never_again() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;

    let created = gq.save(&alice, &create_fields(URL)).await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.body);
    assert!(no_store(&created), "{:?}", created.headers);
    let shown = shown_secrets(&created.body);
    assert_eq!(shown.len(), 1, "{}", created.body);
    let listed = hooks(&gq).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(stored_secret(&gq, &listed[0]).await, shown[0]);
    assert_eq!(listed[0].events, [WebhookEvent::Push].into_iter().collect());

    let page = gq.get(&settings_url("settings_webhooks"), Some(&alice)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains(&shown[0]));
    assert!(shown_secrets(&page.body).is_empty());
    assert!(page.body.contains("configured"), "{}", page.body);
    // The list names the host alone; the rest of the URL may be a credential,
    // so it is only behind a closed `<details>`.
    assert!(page.body.contains("<code>93.184.216.34</code>"), "{}", page.body);
    assert!(no_url_in_the_open(&page.body, URL), "{}", page.body);

    // The async form submit gets the same one-time answer.
    let again = save_async(&gq, &alice, &create_fields("https://93.184.216.34/second")).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert!(no_store(&again));
    assert_eq!(shown_secrets(&again.body).len(), 1);
    assert!(!again.body.contains(&shown[0]));

    let entries = audited(&gq).await;
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(entries.iter().all(|e| e.action == "webhook.create" && e.target == REPO));
    let id = listed[0].id.as_str();
    assert!(
        entries
            .iter()
            .any(|e| e.detail.as_deref() == Some(&format!("id={id} host=93.184.216.34"))),
        "{entries:?}"
    );
    let all = format!("{entries:?}");
    for leaked in [shown[0].as_str(), "hooks/in", "query-marker-366"] {
        assert!(!all.contains(leaked), "{leaked} in {all}");
    }
}

#[tokio::test]
async fn an_own_secret_is_never_shown_even_on_a_refused_save() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let mut fields = create_fields("https://10.0.0.1/hook");
    fields.push(("webhook_secret", OWN_SECRET));

    let refused = gq.save(&alice, &fields).await;
    assert_eq!(refused.status, StatusCode::OK);
    assert!(refused.body.contains("a private address"), "{}", refused.body);
    assert!(!refused.body.contains(OWN_SECRET));
    assert!(hooks(&gq).await.is_empty());

    let mut fields = create_fields(URL);
    fields.push(("webhook_secret", OWN_SECRET));
    let created = gq.save(&alice, &fields).await;
    assert!(!created.body.contains(OWN_SECRET));
    assert!(shown_secrets(&created.body).is_empty());
    let listed = hooks(&gq).await;
    assert_eq!(stored_secret(&gq, &listed[0]).await, OWN_SECRET);
    assert!(!format!("{:?}", audited(&gq).await).contains(OWN_SECRET));
}

#[tokio::test]
async fn refusals_explain_themselves_and_store_nothing() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    for (fields, message) in [
        (create_fields("ftp://93.184.216.34/"), "must start with https://"),
        (create_fields("https://127.0.0.1/"), "a loopback address"),
        (
            vec![
                ("conf_action", "add_webhook"),
                ("reauth", PASSWORD),
                ("webhook_url", URL),
            ],
            "at least one event",
        ),
        (
            {
                let mut fields = create_fields(URL);
                fields.push(("webhook_secret", "short"));
                fields
            },
            "16 to 128 bytes",
        ),
    ] {
        let page = gq.save(&alice, &fields).await;
        assert!(page.body.contains(message), "{message}: {}", page.body);
    }
    assert!(hooks(&gq).await.is_empty());
    assert!(audited(&gq).await.is_empty());
}

#[tokio::test]
async fn edit_rotate_and_delete_are_audited_by_host() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let first = shown_secrets(&gq.save(&alice, &create_fields(URL)).await.body).remove(0);
    let hook = hooks(&gq).await.remove(0);
    let id = hook.id.as_str();

    let edited = gq
        .save(
            &alice,
            &[
                ("conf_action", "edit_webhook"),
                ("reauth", PASSWORD),
                ("webhook_id", id),
                ("webhook_url", "https://93.184.216.35/other"),
                ("webhook_issue", "1"),
                ("webhook_merge_request", "1"),
            ],
        )
        .await;
    assert_eq!(edited.status, StatusCode::OK);
    assert!(shown_secrets(&edited.body).is_empty());
    let after = hooks(&gq).await.remove(0);
    assert_eq!(after.url, "https://93.184.216.35/other");
    assert_eq!(
        after.events,
        [WebhookEvent::Issue, WebhookEvent::MergeRequest].into_iter().collect()
    );
    assert!(!after.active);
    assert_eq!(stored_secret(&gq, &after).await, first);

    let rotated = gq
        .save(
            &alice,
            &[
                ("conf_action", "rotate_webhook_secret"),
                ("reauth", PASSWORD),
                ("webhook_id", id),
            ],
        )
        .await;
    assert!(no_store(&rotated));
    let second = shown_secrets(&rotated.body);
    assert_eq!(second.len(), 1);
    assert_ne!(second[0], first);
    assert_eq!(stored_secret(&gq, &after).await, second[0]);
    let page = gq.get(&settings_url("settings_webhooks"), Some(&alice)).await;
    assert!(!page.body.contains(&second[0]));

    let deleted = gq
        .save(&alice, &[("conf_action", "delete_webhook"), ("webhook_id", id)])
        .await;
    assert_eq!(deleted.status, StatusCode::OK);
    assert!(hooks(&gq).await.is_empty());
    let uid = gq.resolved().await.uid;
    let history =
        gitquarry_core::storage::list_all_keys(gq.ctx.backend().as_ref(), &format!("repos/{uid}/webhooks/.history/"))
            .await
            .unwrap();
    assert!(history.is_empty(), "{history:?}");

    let entries = audited(&gq).await;
    let actions: Vec<&str> = entries.iter().map(|e| e.action.as_str()).collect();
    for action in [
        "webhook.create",
        "webhook.update",
        "webhook.rotate_secret",
        "webhook.delete",
    ] {
        assert!(actions.contains(&action), "{action} missing from {actions:?}");
    }
    let all = format!("{entries:?}");
    for leaked in [first.as_str(), second[0].as_str(), "/other", "hooks/in"] {
        assert!(!all.contains(leaked), "{leaked} in {all}");
    }

    let unknown = gq
        .save(&alice, &[("conf_action", "delete_webhook"), ("webhook_id", "../../x")])
        .await;
    assert!(unknown.body.contains("no such webhook"), "{}", unknown.body);
}

#[tokio::test]
async fn owner_and_maintainer_manage_webhooks_nobody_else() {
    let gq = Instance::new().await;
    gq.user_with_perm("maint", Permission::Maintainer).await;
    gq.user_with_perm("dev", Permission::Developer).await;
    gq.user_with_perm("rep", Permission::Reporter).await;
    let view = settings_url("settings_webhooks");

    for user in ["alice", "maint", "root"] {
        let session = gq.login(user).await;
        let page = gq.get(&view, Some(&session)).await;
        assert_eq!(page.status, StatusCode::OK, "{user}");
        assert!(page.body.contains(r#"value="add_webhook""#), "{user}");
    }
    let maint = gq.login("maint").await;
    let created = gq.save(&maint, &create_fields(URL)).await;
    assert_eq!(shown_secrets(&created.body).len(), 1, "{}", created.body);
    let id = hooks(&gq).await[0].id.to_string();

    for user in ["dev", "rep"] {
        let session = gq.login(user).await;
        assert_eq!(
            gq.get(&view, Some(&session)).await.status,
            StatusCode::FORBIDDEN,
            "{user}"
        );
        for fields in [
            create_fields(URL),
            vec![
                ("conf_action", "rotate_webhook_secret"),
                ("reauth", PASSWORD),
                ("webhook_id", id.as_str()),
            ],
            vec![("conf_action", "delete_webhook"), ("webhook_id", id.as_str())],
        ] {
            let page = gq.save(&session, &fields).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{user} {fields:?}");
            assert!(shown_secrets(&page.body).is_empty());
        }
    }
    assert_eq!(gq.get(&view, None).await.status, StatusCode::SEE_OTHER);

    let alice = gq.login("alice").await;
    let forged = Session {
        cookie: alice.cookie.clone(),
        csrf: String::new(),
    };
    assert_eq!(
        gq.save(&forged, &create_fields(URL)).await.status,
        StatusCode::BAD_REQUEST
    );
    let anonymous = gitquarry_test_support::post_form(&gq.app, &format!("/{REPO}"), None, &create_fields(URL)).await;
    assert_eq!(anonymous.status, StatusCode::BAD_REQUEST);
    assert_eq!(hooks(&gq).await.len(), 1);
}

#[tokio::test]
async fn a_private_repos_webhooks_are_not_found_by_those_who_cant_see_it() {
    let gq = Instance::new().await;
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&gq.ctx, "alice")
        .await
        .unwrap();
    let private = gitquarry_core::domain::repo::create(&gq.ctx, "alice/hidden", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    gq.user("stranger", false).await;
    gq.user("maint", false).await;
    let _ = gitquarry_core::domain::repo::set_permission(
        &gq.ctx,
        &private.uid,
        "maint",
        Some(Permission::Maintainer),
        Locale::En,
    )
    .await
    .unwrap();
    let view = "/alice/hidden?view=settings_webhooks";

    let stranger = gq.login("stranger").await;
    assert_eq!(gq.get(view, Some(&stranger)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(gq.get(view, None).await.status, StatusCode::NOT_FOUND);
    let maint = gq.login("maint").await;
    assert_eq!(gq.get(view, Some(&maint)).await.status, StatusCode::OK);
}

#[tokio::test]
async fn the_form_subscribes_to_merge_request_comments_and_reviews() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let page = gq.get(&settings_url("settings_webhooks"), Some(&alice)).await;
    assert!(
        page.body.contains("name=\"webhook_merge_request_comment\""),
        "{}",
        page.body
    );
    assert!(
        page.body.contains("name=\"webhook_merge_request_review\""),
        "{}",
        page.body
    );

    let created = gq
        .save(
            &alice,
            &[
                ("conf_action", "add_webhook"),
                ("reauth", PASSWORD),
                ("webhook_url", URL),
                ("webhook_merge_request_comment", "1"),
                ("webhook_merge_request_review", "1"),
            ],
        )
        .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.body);
    assert_eq!(
        hooks(&gq).await.remove(0).events,
        [WebhookEvent::MergeRequestComment, WebhookEvent::MergeRequestReview]
            .into_iter()
            .collect()
    );
}

#[tokio::test]
async fn the_form_subscribes_to_new_commits_on_merge_requests_on_their_own() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let page = gq.get(&settings_url("settings_webhooks"), Some(&alice)).await;
    assert!(
        page.body.contains("name=\"webhook_merge_request_updated\""),
        "{}",
        page.body
    );

    let created = gq
        .save(
            &alice,
            &[
                ("conf_action", "add_webhook"),
                ("reauth", PASSWORD),
                ("webhook_url", URL),
                ("webhook_merge_request_updated", "1"),
            ],
        )
        .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.body);
    assert_eq!(
        hooks(&gq).await.remove(0).events,
        [WebhookEvent::MergeRequestUpdated].into_iter().collect()
    );
}

#[tokio::test]
async fn the_webhook_forms_stack_each_field_under_its_own_label() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    let page = gq.save(&alice, &create_fields(URL)).await;
    let id = hooks(&gq).await[0].id.clone();

    for prefix in [
        "webhook-new-url".to_string(),
        "webhook-new-secret".to_string(),
        format!("webhook-{id}-url"),
    ] {
        let start = format!(r#"<div class="field"><label for="{prefix}">"#);
        assert!(page.body.contains(&start), "{prefix}: {}", page.body);
        assert!(
            page.body.contains(&format!(r#"id="{prefix}""#)),
            "{prefix}: {}",
            page.body
        );
    }
    for name in ["webhook_push", "webhook_active"] {
        let start = format!(r#"<div class="field"><label><input type="checkbox" name="{name}""#);
        assert!(page.body.contains(&start), "{name}: {}", page.body);
    }
}

/// The webhook is gone, or signs with another secret, whatever the bucket kept.
#[tokio::test]
async fn a_change_is_audited_when_an_archived_secret_stays_in_the_bucket() {
    let mut gq = Instance::new().await;
    let uid = gq.resolved().await.uid;
    gq.refuse_deletes(&format!("repos/{uid}/webhooks/.history/"));
    let alice = gq.login("alice").await;
    gq.save(&alice, &create_fields(URL)).await;
    let removed = hooks(&gq).await.remove(0);
    gq.save(&alice, &create_fields("https://93.184.216.34/second")).await;
    let rotated = hooks(&gq).await.into_iter().find(|hook| hook.id != removed.id).unwrap();
    let secret = stored_secret(&gq, &rotated).await;

    for (action, audited_as, hook) in [
        ("delete_webhook", "webhook.delete", &removed),
        ("rotate_webhook_secret", "webhook.rotate_secret", &rotated),
    ] {
        let fields = [
            ("conf_action", action),
            ("reauth", PASSWORD),
            ("webhook_id", hook.id.as_str()),
        ];
        let page = gq.save(&alice, &fields).await;

        let entries = audited(&gq).await;
        let of = |e: &&AuditEntry| e.action == audited_as && e.detail == Some(hook.audit_detail());
        assert_eq!(entries.iter().filter(of).count(), 1, "{action}: {entries:?}");
        assert!(page.body.contains("--archived-credentials"), "{action}: {}", page.body);
    }
    let left = hooks(&gq).await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, rotated.id);
    assert_ne!(stored_secret(&gq, &rotated).await, secret);
}

#[tokio::test]
async fn an_edit_with_a_blank_url_keeps_the_stored_one() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;
    gq.save(&alice, &create_fields(URL)).await;
    let id = hooks(&gq).await[0].id.to_string();

    let page = gq
        .save(
            &alice,
            &[
                ("conf_action", "edit_webhook"),
                ("reauth", PASSWORD),
                ("webhook_id", &id),
                ("webhook_url", ""),
                ("webhook_issue", "1"),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let after = hooks(&gq).await.remove(0);
    assert_eq!(after.url, URL);
    assert_eq!(after.events, [WebhookEvent::Issue].into_iter().collect());
    assert!(
        page.body.contains(&format!("<pre>{URL}</pre></details>")),
        "{}",
        page.body
    );
    assert!(no_url_in_the_open(&page.body, URL), "{}", page.body);

    let log = gq
        .get(
            &format!("{}&deliveries={id}", settings_url("settings_webhooks")),
            Some(&alice),
        )
        .await;
    assert_eq!(log.status, StatusCode::OK);
    assert!(!log.body.contains("query-marker-366"), "{}", log.body);
    assert!(!log.body.contains("hooks/in"), "{}", log.body);
}
