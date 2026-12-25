//! `ReleaseApi` over GitHub (kb #516), against `FakeGitHub` where it has
//! the behaviour and a small inline router where it doesn't (a `null`
//! title, a header echoed back, a pagination link off the API).

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use gitquarry_forge_clients::github::GitHubForge;
use gitquarry_forge_clients::{Conditional, DeleteOutcome, Pacing, ReleaseApi, ReleaseFields};
use gitquarry_test_support::fake_github::FakeGitHub;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn quick_pacing() -> Pacing {
    Pacing {
        min_write_gap: Duration::ZERO,
        max_attempts: 2,
        max_inline_wait: Duration::from_secs(5),
    }
}

async fn fake_forge() -> (FakeGitHub, GitHubForge) {
    let fake = FakeGitHub::start("acme", "demo").await;
    let forge = GitHubForge::with_pacing(&fake.repo_url("acme", "demo"), &fake.token, quick_pacing()).unwrap();
    (fake, forge)
}

fn fields(title: &str) -> ReleaseFields {
    ReleaseFields {
        title: title.to_string(),
        notes: format!("notes for {title}"),
        draft: false,
        prerelease: false,
    }
}

fn fresh<T>(answer: Conditional<T>) -> (T, Option<String>) {
    match answer {
        Conditional::Fresh { value, etag } => (value, etag),
        Conditional::NotModified => panic!("expected a fresh answer, got 304"),
    }
}

#[tokio::test]
async fn a_list_spanning_two_pages_is_read_whole_and_offers_no_etag() {
    let (fake, forge) = fake_forge().await;
    let tags: Vec<String> = (1..=101).map(|n| format!("v{n}")).collect();
    let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
    fake.create_tags(&tag_refs).await;
    for tag in &tags {
        forge.create_release(tag, &fields(tag)).await.unwrap();
    }

    let (releases, etag) = fresh(forge.list_releases(None).await.unwrap());

    assert_eq!(releases.len(), 101);
    let mut seen: Vec<&str> = releases.iter().map(|r| r.tag.as_str()).collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 101, "a release was read twice or lost across pages");
    assert!(etag.is_none(), "a multi-page list offered an etag: {etag:?}");
    let pages = fake
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET" && r.path.ends_with("/releases"))
        .count();
    assert_eq!(pages, 2);
}

#[tokio::test]
async fn a_single_page_list_is_conditional_until_it_grows_a_second_page() {
    let (fake, forge) = fake_forge().await;
    let tags: Vec<String> = (1..=101).map(|n| format!("v{n}")).collect();
    let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
    fake.create_tags(&tag_refs).await;
    for tag in &tags[..100] {
        forge.create_release(tag, &fields(tag)).await.unwrap();
    }

    let (releases, etag) = fresh(forge.list_releases(None).await.unwrap());
    assert_eq!(releases.len(), 100);
    let etag = etag.expect("a single-page list offers its etag");
    assert!(matches!(
        forge.list_releases(Some(&etag)).await.unwrap(),
        Conditional::NotModified
    ));
    let last = fake.requests().pop().unwrap();
    assert_eq!(last.headers.get("if-none-match"), Some(&etag));

    forge.create_release("v101", &fields("v101")).await.unwrap();
    let (releases, grown_etag) = fresh(forge.list_releases(Some(&etag)).await.unwrap());
    assert_eq!(releases.len(), 101);
    assert!(grown_etag.is_none());
    let second_page = fake.requests().pop().unwrap();
    assert!(second_page.query.contains("page=2"));
    assert!(
        !second_page.headers.contains_key("if-none-match"),
        "a later page carried the first page's etag"
    );
}

#[tokio::test]
async fn a_draft_is_listed_but_not_resolved_by_tag() {
    let (fake, forge) = fake_forge().await;
    fake.create_tags(&["v1", "v2"]).await;
    let draft = ReleaseFields {
        draft: true,
        ..fields("draft")
    };
    let created = forge.create_release("v1", &draft).await.unwrap();
    assert!(created.fields.draft);
    forge.create_release("v2", &fields("published")).await.unwrap();

    let (releases, _) = fresh(forge.list_releases(None).await.unwrap());
    assert!(releases.iter().any(|r| r.tag == "v1" && r.fields.draft));
    assert!(forge.get_release_by_tag("v1").await.unwrap().is_none());
    let published = forge.get_release_by_tag("v2").await.unwrap().unwrap();
    assert_eq!(published.fields, fields("published"));
    assert!(forge.get_release_by_tag("v3").await.unwrap().is_none());
}

#[tokio::test]
async fn a_release_for_a_missing_tag_is_refused_before_any_post() {
    let (fake, forge) = fake_forge().await;

    let err = forge.create_release("v9", &fields("v9")).await.unwrap_err().to_string();

    assert!(err.contains("does not exist"), "unexpected error: {err}");
    assert!(!err.contains(&fake.token), "the token leaked: {err}");
    let requests = fake.requests();
    assert_eq!(requests.iter().filter(|r| r.method == "POST").count(), 0);
    assert!(
        requests
            .iter()
            .any(|r| r.method == "GET" && r.path.ends_with("/git/ref/tags/v9"))
    );
    assert!(fake.releases().is_empty());
}

#[tokio::test]
async fn a_create_asks_for_legacy_latest_and_never_names_a_commitish() {
    let (fake, forge) = fake_forge().await;
    fake.create_tags(&["v1"]).await;

    forge.create_release("v1", &fields("v1")).await.unwrap();

    let post = fake.requests().into_iter().find(|r| r.method == "POST").unwrap();
    let body: Value = serde_json::from_slice(&post.body).unwrap();
    assert_eq!(body["make_latest"], "legacy");
    assert_eq!(body["tag_name"], "v1");
    assert!(body.get("target_commitish").is_none(), "sent: {body}");
    assert!(body.get("generate_release_notes").is_none(), "sent: {body}");
}

#[tokio::test]
async fn the_digest_survives_a_round_trip() {
    let (fake, forge) = fake_forge().await;
    fake.create_tags(&["v1"]).await;
    let sent = ReleaseFields {
        title: "Release 1".to_string(),
        notes: "line one\n\nline two ✓".to_string(),
        draft: false,
        prerelease: true,
    };

    let created = forge.create_release("v1", &sent).await.unwrap();
    let by_tag = forge.get_release_by_tag("v1").await.unwrap().unwrap();
    let (listed, _) = fresh(forge.list_releases(None).await.unwrap());

    assert_eq!(created.fields.digest(), sent.digest());
    assert_eq!(by_tag.fields.digest(), sent.digest());
    assert_eq!(listed[0].fields.digest(), sent.digest());
    assert_eq!(by_tag.id, created.id);

    let edited = ReleaseFields {
        title: "Release 1, edited".to_string(),
        notes: "new notes".to_string(),
        ..sent
    };
    let updated = forge.update_release(created.id, &edited).await.unwrap();
    assert_eq!(updated.fields.digest(), edited.digest());
    assert_ne!(updated.fields.digest(), sent.digest());

    let reread = forge.get_release(created.id).await.unwrap().unwrap();
    assert_eq!(reread.fields.digest(), edited.digest());
    forge.delete_release(created.id).await.unwrap();
    assert!(forge.get_release(created.id).await.unwrap().is_none());
}

#[test]
fn the_digest_is_pinned_and_separates_fields() {
    // Stored in release links: a change here reads every linked release
    // as changed on both sides. The value is sha256 of 18 zero bytes (two
    // zero u64 lengths, two false flags), checkable with `sha256sum`.
    assert_eq!(
        ReleaseFields::default().digest(),
        "60daa3a5f7dbfa200f8c82840ecf5b42640b70f3b7218a4c6bbd67db542e75a4"
    );
    let split = |title: &str, notes: &str| ReleaseFields {
        title: title.to_string(),
        notes: notes.to_string(),
        ..ReleaseFields::default()
    };
    assert_ne!(split("ab", "c").digest(), split("a", "bc").digest());
    let draft = ReleaseFields {
        draft: true,
        ..ReleaseFields::default()
    };
    let prerelease = ReleaseFields {
        prerelease: true,
        ..ReleaseFields::default()
    };
    assert_ne!(draft.digest(), prerelease.digest());
}

#[tokio::test]
async fn delete_reports_deleted_gone_and_immutable() {
    let (fake, forge) = fake_forge().await;
    fake.create_tags(&["v1", "v2"]).await;
    let first = forge.create_release("v1", &fields("v1")).await.unwrap();
    let second = forge.create_release("v2", &fields("v2")).await.unwrap();

    assert_eq!(forge.delete_release(first.id).await.unwrap(), DeleteOutcome::Deleted);
    assert_eq!(forge.delete_release(first.id).await.unwrap(), DeleteOutcome::Gone);
    fake.immutable(true);
    assert_eq!(forge.delete_release(second.id).await.unwrap(), DeleteOutcome::Immutable);
    assert_eq!(fake.releases().len(), 1);
}

/// One inline forge answering every request through `answer`, recording
/// each request's raw path.
async fn inline_forge(
    answer: fn(&Uri, &HeaderMap) -> axum::response::Response,
) -> (GitHubForge, Arc<Mutex<Vec<String>>>) {
    let paths: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = paths.clone();
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let seen = seen.clone();
        async move {
            seen.lock().unwrap().push(uri.path().to_string());
            answer(&uri, &headers)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let forge = GitHubForge::with_pacing(&format!("http://{addr}/o/r"), "super-secret-token", quick_pacing()).unwrap();
    (forge, paths)
}

#[tokio::test]
async fn the_release_edit_time_is_read_and_null_reads_as_none() {
    let (fake, forge) = fake_forge().await;
    fake.create_tags(&["v1"]).await;
    let created = forge.create_release("v1", &fields("x")).await.unwrap();
    assert!(created.updated_at.is_some());

    fake.set_release_field(created.id, "updated_at", json!("2026-01-03T00:00:00Z"));
    let release = forge.get_release(created.id).await.unwrap().unwrap();
    assert_eq!(release.updated_at.as_deref(), Some("2026-01-03T00:00:00Z"));

    fake.set_release_field(created.id, "updated_at", Value::Null);
    assert_eq!(forge.get_release(created.id).await.unwrap().unwrap().updated_at, None);
}

#[tokio::test]
async fn null_title_and_notes_read_as_empty_and_tags_are_escaped() {
    let (fake, forge) = fake_forge().await;
    fake.create_tags(&["release/v1"]).await;
    let created = forge.create_release("release/v1", &fields("x")).await.unwrap();
    fake.set_release_field(created.id, "name", Value::Null);
    fake.set_release_field(created.id, "body", Value::Null);
    fake.set_release_field(created.id, "published_at", json!("2026-01-02T00:00:00Z"));
    fake.set_release_field(
        created.id,
        "assets",
        json!([
            {"id": 9, "name": "a.tar.gz", "size": 3, "state": "uploaded",
             "digest": "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"},
            {"id": 10, "name": "old.zip", "size": 1, "state": "starter", "digest": null},
        ]),
    );

    let release = forge.get_release_by_tag("release/v1").await.unwrap().unwrap();

    assert_eq!(release.fields, ReleaseFields::default());
    assert_eq!(release.fields.digest(), ReleaseFields::default().digest());
    assert_eq!(release.published_at.as_deref(), Some("2026-01-02T00:00:00Z"));
    assert_eq!(
        release.assets[0].sha256.as_deref(),
        Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
    assert_eq!(release.assets[1].sha256, None);
    assert_eq!(release.assets[1].state, "starter");
    assert!(
        fake.requests()
            .iter()
            .any(|r| r.path == "/api/v3/repos/acme/demo/releases/tags/release%2Fv1")
    );
}

#[tokio::test]
async fn a_dot_segment_tag_is_refused_before_any_request() {
    let (forge, paths) = inline_forge(|_, _| StatusCode::NOT_FOUND.into_response()).await;

    assert!(forge.get_release_by_tag("..").await.is_err());
    assert!(forge.create_release(".", &fields("x")).await.is_err());
    assert!(paths.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_next_link_off_the_api_is_refused() {
    let (forge, _) = inline_forge(|_, _| {
        (
            [(
                "link",
                "<http://elsewhere.invalid/api/v3/repos/o/r/releases?page=2>; rel=\"next\"",
            )],
            axum::Json(json!([])),
        )
            .into_response()
    })
    .await;

    let err = forge.list_releases(None).await.unwrap_err().to_string();
    assert!(err.contains("pagination link leaves"), "unexpected error: {err}");
}

#[tokio::test]
async fn a_list_that_never_ends_is_an_error_at_the_page_cap() {
    let (forge, paths) = inline_forge(|_, headers| {
        let host = headers.get("host").and_then(|h| h.to_str().ok()).unwrap_or_default();
        let link = format!("<http://{host}/api/v3/repos/o/r/releases?page=2>; rel=\"next\"");
        ([("link", link)], axum::Json(json!([]))).into_response()
    })
    .await;

    // A list cut at the cap would read downstream as every later release
    // having been deleted on the forge.
    let err = forge.list_releases(None).await.unwrap_err().to_string();
    assert!(err.contains("runs past 20 pages"), "unexpected error: {err}");
    assert_eq!(paths.lock().unwrap().len(), 20);
}

#[tokio::test]
async fn no_error_carries_the_token_a_forge_echoes_back() {
    let (forge, _) = inline_forge(|_, headers| {
        let presented = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        (StatusCode::FORBIDDEN, format!("denied; you sent {presented}")).into_response()
    })
    .await;
    let token = "super-secret-token";

    let errors = [
        forge.list_releases(Some("W/\"x\"")).await.map(|_| ()).unwrap_err(),
        forge.get_release_by_tag("v1").await.map(|_| ()).unwrap_err(),
        forge.create_release("v1", &fields("v1")).await.map(|_| ()).unwrap_err(),
        forge.update_release(1, &fields("v1")).await.map(|_| ()).unwrap_err(),
        forge.delete_release(1).await.map(|_| ()).unwrap_err(),
    ];

    for err in errors {
        let err = format!("{err:#}");
        assert!(!err.contains(token), "the token leaked: {err}");
        assert!(err.contains("<redacted>"), "the echo was swallowed: {err}");
    }
}
