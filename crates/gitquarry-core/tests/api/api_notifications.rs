//! `/_api/v1/notifications` and the subscription to an issue, with a real
//! `gitquarry-tracker` behind them. An inbox goes by what its account may read: a token
//! that may do less is told less, and not that there is more.

use crate::api_tracker_confidential::{Fixture, HIDDEN, fixture, json, uid_of};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, Permission};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::{Page, background_done, send};
use gitquarry_tracker::storage::issue_questions::Person;
use gitquarry_tracker::storage::issue_subscribers;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::MAX_ISSUE_SUBSCRIBERS;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const READS: &[(Subject, Level)] = &[(Subject::Issues, Level::Read)];
const WRITES: &[(Subject, Level)] = &[(Subject::Issues, Level::Write)];
const READS_ALL: &[(Subject, Level)] = &[
    (Subject::Issues, Level::Read),
    (Subject::ConfidentialIssues, Level::Read),
];
const WRITES_ALL: &[(Subject, Level)] = &[
    (Subject::Issues, Level::Write),
    (Subject::ConfidentialIssues, Level::Write),
];

async fn ask(fx: &Fixture, bearer: &str, method: Method, path: &str, body: Option<Value>) -> Page {
    let app = axum::Router::new()
        .merge(api::router(&fx.ctx))
        .with_state(Arc::clone(&fx.ctx));
    let request = Request::builder()
        .method(method)
        .uri(format!("/_api/v1{path}"))
        .header(header::HOST, "gq.example")
        .header(header::AUTHORIZATION, bearer)
        .header(header::CONTENT_TYPE, "application/json");
    let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    send(&app, request.body(body).unwrap()).await
}

async fn list(fx: &Fixture, bearer: &str, query: &str) -> Value {
    let page = ask(fx, bearer, Method::GET, &format!("/notifications{query}"), None).await;
    assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.body);
    json(&page)
}

/// The issues listed and the unread count.
async fn told(fx: &Fixture, bearer: &str) -> (Vec<u64>, u64) {
    let page = list(fx, bearer, "").await;
    let items = page["items"].as_array().unwrap().iter();
    let numbers = items.map(|item| item["issue"].as_u64().unwrap()).collect();
    (numbers, page["unread"].as_u64().unwrap())
}

async fn mark(fx: &Fixture, bearer: &str, query: &str, named: Value) -> Page {
    let body = json!({ "notifications": named });
    ask(
        fx,
        bearer,
        Method::POST,
        &format!("/notifications/read{query}"),
        Some(body),
    )
    .await
}

fn assert_error(page: &Page, status: StatusCode, code: &str) {
    assert_eq!(page.status, status, "{}", page.body);
    assert_eq!(json(page)["code"], code);
}

/// [`fixture`] with `dave` mentioned by alice on #1 and on [`HIDDEN`], in that order.
async fn mentioned() -> Fixture {
    let fx = fixture().await;
    let (_, alice) = fx.token("alice", Permission::Owner, WRITES_ALL).await;
    for number in [1, HIDDEN] {
        let path = format!("/issues/{number}/comments");
        let body = json!({ "body": "@dave @carol look" });
        let page = fx.call_as(&alice, Method::POST, &path, Some(&body)).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        background_done(&fx.tracker).await;
    }
    fx
}

#[tokio::test]
async fn a_token_is_told_only_of_what_it_may_read() {
    let fx = mentioned().await;
    let (_, all) = fx.token("dave", Permission::Developer, READS_ALL).await;
    assert_eq!(told(&fx, &all).await, (vec![HIDDEN, 1], 2));
    let listed = list(&fx, &all, "").await;
    let of_hidden = &listed["items"][0];
    assert_eq!(of_hidden["confidential"], true, "{listed}");
    assert_eq!(
        (&of_hidden["repo"], &of_hidden["repo_uid"], &of_hidden["reason"]),
        (&json!("alice/proj"), &json!(fx.repo), &json!("mentioned"))
    );
    assert_eq!(of_hidden["read"], false);
    assert_eq!(listed["items"][1]["title"], "one");
    assert_eq!(listed["items"][1]["confidential"], false);

    for (what, ceiling, levels) in [
        ("without the permission", Permission::Developer, READS),
        ("up to reporter", Permission::Reporter, READS_ALL),
    ] {
        let (_, bearer) = fx.token("dave", ceiling, levels).await;
        assert_eq!(told(&fx, &bearer).await, (vec![1], 1), "{what}");
    }
    let (_, carol) = fx.token("carol", Permission::Reporter, READS_ALL).await;
    assert_eq!(told(&fx, &carol).await, (vec![1], 1));

    let (_, elsewhere) = fx
        .token("dave", Permission::Developer, &[(Subject::MergeRequests, Level::Write)])
        .await;
    let page = ask(&fx, &elsewhere, Method::GET, "/notifications", None).await;
    assert_error(&page, StatusCode::FORBIDDEN, "forbidden");
}

/// One on another repo says nothing of those of this one.
#[tokio::test]
async fn a_token_that_names_another_repo_is_told_nothing() {
    let fx = mentioned().await;
    let other = gitquarry_core::domain::repo::create(&fx.ctx, "dave/own", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;
    let grant = ApiGrant {
        permissions: WRITES_ALL.iter().copied().collect(),
        ..ApiGrant::default()
    };
    let dave = uid_of(&fx.ctx, "dave").await;
    let repos = BTreeMap::from([(other, Permission::Developer)]);
    let made = pat::create_api(&fx.ctx, &dave, "other", repos, grant, Lifetime::Default).await;
    let bearer = format!("Bearer {}", made.unwrap().unwrap().1);
    assert_eq!(told(&fx, &bearer).await, (vec![], 0));

    let (_, all) = fx.token("dave", Permission::Developer, READS_ALL).await;
    let listed = list(&fx, &all, "").await;
    let marked = mark(&fx, &bearer, "", named(&listed)).await;
    assert_eq!(json(&marked)["marked"], 0, "{}", marked.body);
    assert_eq!(told(&fx, &all).await.1, 2);
}

/// What a listing says of each of its items, as marking takes them.
fn named(listed: &Value) -> Value {
    let items = listed["items"].as_array().unwrap().iter();
    items
        .map(|item| json!({ "repo_uid": item["repo_uid"], "issue": item["issue"], "at": item["at"] }))
        .collect()
}

#[tokio::test]
async fn marking_takes_what_the_token_may_write_and_is_silent_on_the_rest() {
    let fx = mentioned().await;
    let (_, all) = fx.token("dave", Permission::Developer, WRITES_ALL).await;
    let listed = named(&list(&fx, &all, "").await);

    let (_, reads) = fx.token("dave", Permission::Developer, READS_ALL).await;
    let refused = mark(&fx, &reads, "", listed.clone()).await;
    assert_error(&refused, StatusCode::FORBIDDEN, "forbidden");

    let dry = mark(&fx, &all, "?dry_run=true", listed.clone()).await;
    assert_eq!(json(&dry)["marked"], 2, "{}", dry.body);
    assert_eq!(told(&fx, &all).await.1, 2, "a dry run marked something");

    // Something happened since.
    let mut older = listed.clone();
    older[1]["at"] = json!("2026-01-01T00:00:00Z");
    let kept = mark(&fx, &all, "", json!([older[1]])).await;
    assert_eq!(json(&kept)["marked"], 0, "{}", kept.body);

    // Reading a confidential issue isn't enough to mark it.
    let reader = &[
        (Subject::Issues, Level::Write),
        (Subject::ConfidentialIssues, Level::Read),
    ];
    for levels in [WRITES, reader] {
        let (_, bearer) = fx.token("dave", Permission::Developer, levels).await;
        let hidden = mark(&fx, &bearer, "", json!([listed[0]])).await;
        let mut missing = listed[0].clone();
        missing["issue"] = json!(9);
        let missing = mark(&fx, &bearer, "", json!([missing])).await;
        assert_eq!((hidden.status, &hidden.body), (missing.status, &missing.body));
        assert_eq!(json(&hidden)["marked"], 0);
    }

    let (_, public) = fx.token("dave", Permission::Developer, WRITES).await;
    let marked = mark(&fx, &public, "", listed.clone()).await;
    assert_eq!(json(&marked)["marked"], 1, "{}", marked.body);
    assert_eq!(told(&fx, &all).await, (vec![HIDDEN, 1], 1));
    let unread = list(&fx, &all, "?unread=true").await;
    assert_eq!(named(&unread), json!([listed[0]]));

    let marked = mark(&fx, &all, "", listed).await;
    assert_eq!(
        json(&marked)["marked"],
        1,
        "the one already read counted: {}",
        marked.body
    );
    assert_eq!(told(&fx, &all).await, (vec![HIDDEN, 1], 0));
}

#[tokio::test]
async fn a_listing_is_paged_and_bad_input_is_refused() {
    let fx = mentioned().await;
    let (_, all) = fx.token("dave", Permission::Developer, WRITES_ALL).await;
    let first = list(&fx, &all, "?limit=1").await;
    assert_eq!(
        (&first["items"][0]["issue"], &first["unread"]),
        (&json!(HIDDEN), &json!(2))
    );
    let cursor = first["next_cursor"].as_str().unwrap();
    let second = list(&fx, &all, &format!("?limit=1&cursor={cursor}")).await;
    assert_eq!(
        (&second["items"][0]["issue"], &second["next_cursor"]),
        (&json!(1), &Value::Null)
    );
    // A cursor is of its own listing and token.
    let (_, other) = fx.token("dave", Permission::Developer, READS_ALL).await;
    for (bearer, query) in [(&all, "unread=true&"), (&other, "")] {
        let path = format!("/notifications?{query}cursor={cursor}");
        let page = ask(&fx, bearer, Method::GET, &path, None).await;
        assert_error(&page, StatusCode::BAD_REQUEST, "invalid_cursor");
    }
    let page = ask(&fx, &all, Method::GET, "/notifications?unread=maybe", None).await;
    assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter");

    let one = json!({ "repo_uid": fx.repo, "issue": 1, "at": "x" });
    let many = Value::from(vec![one.clone(); 201]);
    let mut nowhere = one;
    nowhere["repo_uid"] = json!("../users");
    for named in [many, json!([nowhere]), json!([{ "issue": 1 }]), json!("all")] {
        let page = mark(&fx, &all, "", named).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    }
}

async fn choose(fx: &Fixture, bearer: &str, path: &str, state: &str) -> Page {
    let body = json!({ "state": state });
    fx.call_as(bearer, Method::PATCH, path, Some(&body)).await
}

#[tokio::test]
async fn a_reader_chooses_what_an_issue_tells_them() {
    let fx = fixture().await;
    let path = "/issues/1/subscription";
    let (_, carol) = fx.token("carol", Permission::Reporter, WRITES).await;
    let held = async |bearer: &str| {
        let page = fx.call_as(bearer, Method::GET, path, None).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        json(&page)
    };
    assert_eq!(held(&carol).await, json!({ "state": "default" }));
    let dry = choose(&fx, &carol, &format!("{path}?dry_run=true"), "subscribed").await;
    assert_eq!(json(&dry), json!({ "state": "subscribed" }));
    assert_eq!(held(&carol).await["state"], "default");

    let set = choose(&fx, &carol, path, "subscribed").await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.body);
    assert_eq!(held(&carol).await["state"], "subscribed");
    assert_eq!(held(&fx.bearer).await["state"], "default", "somebody else's was told");
    let comment = json!({ "body": "news" });
    let page = fx
        .call_as(&fx.bearer, Method::POST, "/issues/1/comments", Some(&comment))
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    background_done(&fx.tracker).await;
    assert_eq!(told(&fx, &carol).await, (vec![1], 1));

    let trail = audit::list_recent(&fx.ctx.backend(), &fx.ctx.cipher).await.unwrap();
    let found = trail.iter().find(|entry| entry.action == "issue.subscription");
    let entry = found.expect("not audited");
    assert_eq!(entry.actor, "carol");
    let detail = entry.detail.as_deref().unwrap();
    assert!(detail.ends_with(" subscribed"), "{detail}");

    let (_, reads) = fx.token("carol", Permission::Reporter, READS).await;
    assert_error(
        &choose(&fx, &reads, path, "muted").await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    let page = choose(&fx, &carol, path, "loud").await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let other = json!({ "state": "muted", "username": "bob" });
    let page = fx.call_as(&carol, Method::PATCH, path, Some(&other)).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
}

#[tokio::test]
async fn a_subscription_to_a_hidden_issue_answers_as_to_one_never_filed() {
    let fx = fixture().await;
    let path = "/issues/N/subscription";
    fx.hidden_as_missing(Method::GET, path, None).await;
    for state in ["default", "subscribed", "muted"] {
        let body = format!(r#"{{"state":"{state}"}}"#);
        let page = fx.hidden_as_missing(Method::PATCH, path, Some(&body)).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND);
    }
    let stored = issue_subscribers::get(fx.ctx.backend().as_ref(), &fx.ctx.cipher, &fx.repo, HIDDEN).await;
    assert!(stored.unwrap().muted.is_empty());
}

#[tokio::test]
async fn an_issue_takes_so_many_subscriptions() {
    let fx = fixture().await;
    let people: Vec<Person> = (0..=MAX_ISSUE_SUBSCRIBERS)
        .map(|n| Person {
            username: format!("user{n}"),
            uid: Uid::new(),
        })
        .collect();
    let (backend, cipher) = (fx.ctx.backend(), &fx.ctx.cipher);
    issue_subscribers::add(backend.as_ref(), cipher, &fx.repo, 1, &people)
        .await
        .unwrap();
    let (_, carol) = fx.token("carol", Permission::Reporter, WRITES).await;
    for path in ["/issues/1/subscription?dry_run=true", "/issues/1/subscription"] {
        let page = choose(&fx, &carol, path, "subscribed").await;
        assert_error(&page, StatusCode::CONFLICT, "limit_reached");
    }
    let page = choose(&fx, &carol, "/issues/1/subscription", "muted").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let held = issue_subscribers::get(backend.as_ref(), cipher, &fx.repo, 1)
        .await
        .unwrap();
    assert_eq!((held.accounts.len(), held.muted.len()), (MAX_ISSUE_SUBSCRIBERS, 1));
}
