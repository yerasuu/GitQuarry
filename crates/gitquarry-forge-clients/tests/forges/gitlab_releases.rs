//! `ReleaseApi` over GitLab, against `FakeGitLab`: releases keyed by tag,
//! no draft or prerelease state, assets as links the client never moves.

use axum::http::{HeaderMap, header};
use axum::response::IntoResponse;
use gitquarry_forge_clients::gitlab::GitLabForge;
use gitquarry_forge_clients::{Conditional, DeleteOutcome, ForgeError, Pacing, ReleaseApi, ReleaseFields};
use gitquarry_test_support::fake_gitlab::FakeGitLab;
use gitquarry_test_support::git;
use std::time::Duration;

const PROJECT: &str = "acme/sub/demo";

fn quick_pacing() -> Pacing {
    Pacing {
        min_write_gap: Duration::ZERO,
        max_attempts: 2,
        max_inline_wait: Duration::from_secs(5),
    }
}

async fn fake_forge() -> (FakeGitLab, GitLabForge) {
    let fake = FakeGitLab::start(PROJECT).await;
    let forge = GitLabForge::with_pacing(&fake.repo_url(), &fake.token, quick_pacing()).unwrap();
    (fake, forge)
}

async fn add_tags(fake: &FakeGitLab, names: &[&str]) {
    let tree = git(&fake.git_dir, &["mktree"]).await;
    let commit = git(&fake.git_dir, &["commit-tree", &tree, "-m", "init"]).await;
    for name in names {
        git(&fake.git_dir, &["tag", name, &commit]).await;
    }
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
async fn a_release_is_created_read_back_edited_and_deleted_by_tag() {
    let (fake, forge) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;

    let created = forge.create_release("v1", &fields("One")).await.unwrap();
    assert_eq!(created.tag, "v1");
    assert_eq!(created.fields, fields("One"));
    assert!(created.published_at.is_some());
    let post = fake.requests().into_iter().find(|r| r.method == "POST").unwrap();
    assert_eq!(post.headers["private-token"], fake.token);
    assert!(!post.headers.contains_key("authorization"));
    assert_eq!(post.path, "/api/v4/projects/acme%2Fsub%2Fdemo/releases");
    let sent: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
    assert!(sent.get("ref").is_none(), "{sent}");

    assert_eq!(forge.get_release(created.id).await.unwrap().unwrap().id, created.id);
    assert_eq!(forge.get_release_by_tag("v1").await.unwrap().unwrap().id, created.id);
    assert!(forge.get_release_by_tag("nope").await.unwrap().is_none());

    let edited = ReleaseFields {
        title: "Uno".to_string(),
        notes: "changed".to_string(),
        ..fields("Uno")
    };
    let updated = forge.update_release(created.id, &edited).await.unwrap();
    assert_eq!(updated.fields, edited);
    assert_eq!(updated.id, created.id);

    assert_eq!(forge.delete_release(created.id).await.unwrap(), DeleteOutcome::Deleted);
    assert_eq!(forge.delete_release(created.id).await.unwrap(), DeleteOutcome::Gone);
    assert!(
        fake.requests()
            .iter()
            .all(|r| r.method != "DELETE" || r.path.ends_with("/releases/v1"))
    );
}

#[tokio::test]
async fn a_tag_with_a_slash_is_addressed_as_one_encoded_segment() {
    let (fake, forge) = fake_forge().await;
    add_tags(&fake, &["rel/1.0"]).await;

    let created = forge.create_release("rel/1.0", &fields("Rel")).await.unwrap();
    let found = forge.get_release_by_tag("rel/1.0").await.unwrap().unwrap();

    assert_eq!(found.id, created.id);
    let get = fake.requests().into_iter().rfind(|r| r.method == "GET").unwrap();
    assert!(get.path.ends_with("/releases/rel%2F1.0"), "{}", get.path);
}

#[tokio::test]
async fn a_draft_or_prerelease_is_refused_and_a_listed_release_never_is_one() {
    let (fake, forge) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;

    for flagged in [
        ReleaseFields {
            draft: true,
            ..fields("One")
        },
        ReleaseFields {
            prerelease: true,
            ..fields("One")
        },
    ] {
        let err = forge.create_release("v1", &flagged).await.unwrap_err();
        assert!(err.to_string().contains("no draft or prerelease"), "{err:#}");
    }
    assert!(fake.requests().iter().all(|r| r.method != "POST"));

    let caps = forge.capabilities();
    assert!(!caps.drafts && !caps.prerelease && !caps.binary_assets);
}

#[tokio::test]
async fn asset_links_are_left_alone_and_never_listed_as_files() {
    let (fake, forge) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;
    let created = forge.create_release("v1", &fields("One")).await.unwrap();
    fake.add_link("v1", "installer", "https://cdn.example.com/installer.exe");

    let (releases, _) = fresh(forge.list_releases(None).await.unwrap());
    assert!(releases[0].assets.is_empty());
    forge.update_release(created.id, &fields("Uno")).await.unwrap();

    let stored = &fake.releases()[0].body;
    assert_eq!(stored["assets"]["links"][0]["name"], "installer");
    let sent: serde_json::Value =
        serde_json::from_slice(&fake.requests().into_iter().rfind(|r| r.method == "PUT").unwrap().body).unwrap();
    assert!(sent.get("assets").is_none(), "{sent}");
    let err = forge
        .upload_asset(created.id, "a.bin", Box::new(std::io::Cursor::new(vec![1])), 1)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("links, not files"), "{err:#}");
}

#[tokio::test]
async fn a_release_for_a_missing_tag_is_refused_before_anything_is_written() {
    let (fake, forge) = fake_forge().await;

    let err = forge.create_release("ghost", &fields("Ghost")).await.unwrap_err();

    assert!(err.to_string().contains("does not exist"), "{err:#}");
    assert!(fake.requests().iter().all(|r| r.method != "POST"));
}

#[tokio::test]
async fn a_fresh_client_finds_a_release_by_an_id_it_never_listed() {
    let (fake, forge) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;
    let id = forge.create_release("v1", &fields("One")).await.unwrap().id;
    let fresh_client = || GitLabForge::with_pacing(&fake.repo_url(), &fake.token, quick_pacing()).unwrap();

    assert_eq!(fresh_client().get_release(id).await.unwrap().unwrap().tag, "v1");
    let edited = fresh_client().update_release(id, &fields("Uno")).await.unwrap();
    assert_eq!(edited.fields, fields("Uno"));

    assert!(fresh_client().get_release(42).await.unwrap().is_none());
    assert!(fresh_client().update_release(42, &fields("Uno")).await.is_err());
    assert_eq!(fresh_client().delete_release(42).await.unwrap(), DeleteOutcome::Gone);
    fake.forbid(true);
    assert!(
        fresh_client().get_release(42).await.is_err(),
        "a failed lookup read as a vanished release"
    );
    fake.forbid(false);

    assert_eq!(fresh_client().delete_release(id).await.unwrap(), DeleteOutcome::Deleted);
    assert!(fake.releases().is_empty());
}

#[tokio::test]
async fn a_list_spanning_pages_is_read_whole_by_link_or_by_x_next_page() {
    for link in [true, false] {
        let (fake, forge) = fake_forge().await;
        fake.page_size(2);
        fake.omit_link(!link);
        let tags: Vec<String> = (1..=5).map(|n| format!("v{n}")).collect();
        add_tags(&fake, &tags.iter().map(String::as_str).collect::<Vec<_>>()).await;
        for tag in &tags {
            forge.create_release(tag, &fields(tag)).await.unwrap();
        }

        let (releases, etag) = fresh(forge.list_releases(None).await.unwrap());

        let mut seen: Vec<&str> = releases.iter().map(|r| r.tag.as_str()).collect();
        seen.sort_unstable();
        assert_eq!(seen, ["v1", "v2", "v3", "v4", "v5"], "link: {link}");
        assert!(etag.is_none());
        let pages = fake
            .requests()
            .into_iter()
            .filter(|r| r.method == "GET" && r.path.ends_with("/releases"))
            .count();
        assert_eq!(pages, 3, "link: {link}");
    }
}

#[tokio::test]
async fn a_pagination_link_off_the_api_is_refused_and_the_token_stays_home() {
    let (fake, forge) = fake_forge().await;
    fake.page_size(1);
    add_tags(&fake, &["v1", "v2"]).await;
    forge.create_release("v1", &fields("One")).await.unwrap();
    forge.create_release("v2", &fields("Two")).await.unwrap();
    fake.link_override(Some("http://127.0.0.1:1/elsewhere?page=2"));

    let err = forge.list_releases(None).await.unwrap_err();

    assert!(err.to_string().contains("pagination link leaves"), "{err:#}");
}

#[tokio::test]
async fn a_pagination_link_climbing_out_of_the_api_path_is_refused() {
    let app = axum::Router::new().fallback(|req: axum::extract::Request| async move {
        let host = req.headers()[header::HOST].to_str().unwrap().to_string();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::LINK,
            format!("<http://{host}/api/v4/../../internal?page=2>; rel=\"next\"")
                .parse()
                .unwrap(),
        );
        (headers, axum::Json(serde_json::json!([]))).into_response()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let forge = GitLabForge::with_pacing(&format!("http://{addr}/acme/demo"), "secret", quick_pacing()).unwrap();

    let err = forge.list_releases(None).await.unwrap_err();

    assert!(err.to_string().contains("pagination link leaves"), "{err:#}");
}

#[tokio::test]
async fn a_list_past_the_page_cap_is_an_error_not_a_truncated_list() {
    let app = axum::Router::new().fallback(|req: axum::extract::Request| async move {
        let host = req.headers()[header::HOST].to_str().unwrap().to_string();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::LINK,
            format!("<http://{host}/api/v4/projects/acme%2Fdemo/releases?page=2>; rel=\"next\"")
                .parse()
                .unwrap(),
        );
        (headers, axum::Json(serde_json::json!([]))).into_response()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let forge = GitLabForge::with_pacing(&format!("http://{addr}/acme/demo"), "secret", quick_pacing()).unwrap();

    let err = forge.list_releases(None).await.unwrap_err();

    assert!(err.to_string().contains("runs past"), "{err:#}");
}

#[tokio::test]
async fn a_rate_limited_list_is_waited_out_and_a_forbidden_one_fails_redacted() {
    let (fake, forge) = fake_forge().await;
    fake.limit_next(1);
    let started = std::time::Instant::now();
    fresh(forge.list_releases(None).await.unwrap());
    assert!(started.elapsed() >= Duration::from_millis(900));

    fake.forbid(true);
    let err = forge.list_releases(None).await.unwrap_err();
    assert!(
        matches!(err.downcast_ref(), Some(ForgeError::Status { status: 403, .. })),
        "{err:#}"
    );
    assert!(!format!("{err:#}").contains(&fake.token));
}
