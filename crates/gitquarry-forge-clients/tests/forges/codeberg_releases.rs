//! `ReleaseApi` over Gitea/Forgejo, against `FakeGitea`, and a small inline
//! router where the fake has no such behaviour (a pagination link off the
//! API).

use axum::http::{HeaderMap, header};
use axum::response::IntoResponse;
use gitquarry_forge_clients::codeberg::CodebergForge;
use gitquarry_forge_clients::{
    AssetError, Cidr, Conditional, DeleteOutcome, ForgeError, Pacing, RedirectPolicy, ReleaseApi, ReleaseFields,
    Resolver, SystemResolver,
};
use gitquarry_test_support::fake_gitea::FakeGitea;
use gitquarry_test_support::git;
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

fn quick_pacing() -> Pacing {
    Pacing {
        min_write_gap: Duration::ZERO,
        max_attempts: 2,
        max_inline_wait: Duration::from_secs(5),
    }
}

/// A client whose redirect policy vouches for 127.0.0.1, where the fake's
/// storage host listens.
fn forge_for(fake: &FakeGitea) -> CodebergForge {
    let policy = RedirectPolicy::new(
        Arc::new(SystemResolver) as Arc<dyn Resolver>,
        vec!["127.0.0.1/32".parse::<Cidr>().unwrap()],
    );
    CodebergForge::with_pacing(&fake.repo_url("acme", "demo"), &fake.token, quick_pacing())
        .unwrap()
        .with_asset_redirects(policy)
}

async fn fake_forge() -> (FakeGitea, CodebergForge) {
    let fake = FakeGitea::start("acme", "demo").await;
    let forge = forge_for(&fake);
    (fake, forge)
}

async fn add_tags(fake: &FakeGitea, names: &[&str]) {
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

fn payload() -> Vec<u8> {
    (0..200_000u32).map(|i| (i % 251) as u8).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn a_release_is_created_read_back_edited_and_deleted() {
    let (fake, forge) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;

    let created = forge.create_release("v1", &fields("One")).await.unwrap();
    assert_eq!(created.tag, "v1");
    assert_eq!(created.fields, fields("One"));
    assert!(created.published_at.is_some());
    let post = fake.requests().into_iter().find(|r| r.method == "POST").unwrap();
    assert_eq!(post.headers["authorization"], format!("token {}", fake.token));
    let sent: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
    assert!(sent.get("target_commitish").is_none(), "{sent}");

    assert_eq!(forge.get_release(created.id).await.unwrap().unwrap().id, created.id);
    assert_eq!(forge.get_release_by_tag("v1").await.unwrap().unwrap().id, created.id);
    assert!(forge.get_release(999).await.unwrap().is_none());
    assert!(forge.get_release_by_tag("nope").await.unwrap().is_none());

    let edited = ReleaseFields {
        title: "Uno".to_string(),
        notes: "changed".to_string(),
        draft: false,
        prerelease: true,
    };
    let updated = forge.update_release(created.id, &edited).await.unwrap();
    assert_eq!(updated.fields, edited);

    assert_eq!(forge.delete_release(created.id).await.unwrap(), DeleteOutcome::Deleted);
    assert_eq!(forge.delete_release(created.id).await.unwrap(), DeleteOutcome::Gone);
}

#[tokio::test]
async fn a_draft_has_no_published_date_and_is_never_found_by_tag() {
    let (fake, forge) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;
    let draft = ReleaseFields {
        draft: true,
        ..fields("One")
    };

    let created = forge.create_release("v1", &draft).await.unwrap();

    assert!(created.fields.draft);
    assert!(created.published_at.is_none(), "Gitea stamps a draft anyway");
    assert!(forge.get_release_by_tag("v1").await.unwrap().is_none());
    let (listed, _) = fresh(forge.list_releases(None).await.unwrap());
    assert_eq!(listed.len(), 1);
}

#[tokio::test]
async fn a_release_for_a_missing_tag_is_refused_before_anything_is_written() {
    let (fake, forge) = fake_forge().await;

    let err = forge.create_release("ghost", &fields("Ghost")).await.unwrap_err();

    assert!(err.to_string().contains("does not exist"), "{err:#}");
    assert!(fake.requests().iter().all(|r| r.method != "POST"));
}

#[tokio::test]
async fn a_list_spanning_pages_is_read_whole_and_offers_no_etag() {
    let (fake, forge) = fake_forge().await;
    fake.page_size(2);
    let tags: Vec<String> = (1..=5).map(|n| format!("v{n}")).collect();
    add_tags(&fake, &tags.iter().map(String::as_str).collect::<Vec<_>>()).await;
    for tag in &tags {
        forge.create_release(tag, &fields(tag)).await.unwrap();
    }

    let (releases, etag) = fresh(forge.list_releases(None).await.unwrap());

    let mut seen: Vec<&str> = releases.iter().map(|r| r.tag.as_str()).collect();
    seen.sort_unstable();
    assert_eq!(seen, ["v1", "v2", "v3", "v4", "v5"]);
    assert!(etag.is_none());
    let pages = fake
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET" && r.path.ends_with("/releases"))
        .count();
    assert_eq!(pages, 3);
}

#[tokio::test]
async fn a_pagination_link_off_the_api_is_refused_and_the_token_stays_home() {
    let app = axum::Router::new().fallback(|| async {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::LINK,
            "<http://127.0.0.1:1/elsewhere?page=2>; rel=\"next\"".parse().unwrap(),
        );
        (headers, axum::Json(serde_json::json!([]))).into_response()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let forge = CodebergForge::with_pacing(&format!("http://{addr}/acme/demo"), "secret", quick_pacing()).unwrap();

    let err = forge.list_releases(None).await.unwrap_err();

    assert!(err.to_string().contains("pagination link leaves"), "{err:#}");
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

#[tokio::test]
async fn an_attachment_round_trips_and_the_storage_host_never_sees_the_token() {
    let (fake, forge) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;
    let release = forge.create_release("v1", &fields("One")).await.unwrap();
    let data = payload();

    let uploaded = forge
        .upload_asset(
            release.id,
            "tool v1.tar.gz",
            Box::new(Cursor::new(data.clone())),
            data.len() as u64,
        )
        .await
        .unwrap();

    assert_eq!(uploaded.name, "tool v1.tar.gz");
    assert_eq!(uploaded.size, data.len() as u64);
    assert!(uploaded.sha256.is_none(), "Gitea reports no digest");
    assert_eq!(uploaded.state, "uploaded");
    assert_eq!(fake.assets()[0].body, data);
    let post = fake
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path.ends_with("/assets"))
        .unwrap();
    assert!(post.headers["content-type"].starts_with("multipart/form-data"));
    assert_eq!(post.headers["authorization"], format!("token {}", fake.token));

    let scratch = tempfile::tempdir().unwrap();
    let got = forge.download_asset(&uploaded, scratch.path()).await.unwrap();
    assert_eq!(std::fs::read(got.path()).unwrap(), data);
    assert_eq!(got.sha256, sha256_hex(&data));
    let requests = fake.requests();
    let storage = requests.iter().rfind(|r| r.method == "DOWNLOAD").unwrap();
    assert_eq!(storage.query, fake.signed_query());
    assert!(
        !storage.headers.contains_key("authorization"),
        "token sent to the storage host"
    );
    drop(got);
    assert!(std::fs::read_dir(scratch.path()).unwrap().next().is_none());

    let (listed, _) = fresh(forge.list_releases(None).await.unwrap());
    assert_eq!(listed[0].assets.len(), 1);
    assert_eq!(listed[0].assets[0].id, uploaded.id);
}

#[tokio::test]
async fn a_fresh_client_finds_an_attachment_it_never_saw_and_deletes_it() {
    let (fake, first) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;
    let release = first.create_release("v1", &fields("One")).await.unwrap();
    let uploaded = first
        .upload_asset(release.id, "a.bin", Box::new(Cursor::new(vec![1, 2, 3])), 3)
        .await
        .unwrap();
    let second = forge_for(&fake);

    let scratch = tempfile::tempdir().unwrap();
    let got = second.download_asset(&uploaded, scratch.path()).await.unwrap();
    assert_eq!(std::fs::read(got.path()).unwrap(), [1, 2, 3]);
    assert_eq!(second.delete_asset(uploaded.id).await.unwrap(), DeleteOutcome::Deleted);
    assert_eq!(second.delete_asset(uploaded.id).await.unwrap(), DeleteOutcome::Gone);
    assert!(fake.assets().is_empty());
}

#[tokio::test]
async fn a_download_that_breaks_the_listed_size_leaves_nothing_behind() {
    let (fake, forge) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;
    let release = forge.create_release("v1", &fields("One")).await.unwrap();
    let uploaded = forge
        .upload_asset(release.id, "a.bin", Box::new(Cursor::new(vec![7; 1000])), 1000)
        .await
        .unwrap();
    let scratch = tempfile::tempdir().unwrap();

    fake.download_override(Some(&[7; 10]));
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(
        matches!(err.downcast_ref(), Some(AssetError::SizeMismatch { .. })),
        "{err:#}"
    );

    fake.download_override(Some(&[7; 2000]));
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(
        matches!(err.downcast_ref(), Some(AssetError::SizeMismatch { expected: 1000 })),
        "{err:#}"
    );

    assert!(std::fs::read_dir(scratch.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn an_attachment_served_directly_needs_no_redirect_and_a_private_redirect_is_refused() {
    let (fake, _) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;
    let strict = CodebergForge::with_pacing(&fake.repo_url("acme", "demo"), &fake.token, quick_pacing()).unwrap();
    let release = strict.create_release("v1", &fields("One")).await.unwrap();
    let uploaded = strict
        .upload_asset(release.id, "a.bin", Box::new(Cursor::new(vec![9; 64])), 64)
        .await
        .unwrap();
    let scratch = tempfile::tempdir().unwrap();

    let err = strict.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(format!("{err:#}").contains("refused"), "{err:#}");
    assert!(!format!("{err:#}").contains("X-Amz-Signature"));

    fake.serve_direct(true);
    let got = strict.download_asset(&uploaded, scratch.path()).await.unwrap();
    assert_eq!(std::fs::read(got.path()).unwrap(), vec![9; 64]);
}

#[tokio::test]
async fn an_upload_source_of_the_wrong_length_is_refused_and_a_failed_upload_is_not_repeated() {
    let (fake, forge) = fake_forge().await;
    add_tags(&fake, &["v1"]).await;
    let release = forge.create_release("v1", &fields("One")).await.unwrap();

    let err = forge
        .upload_asset(release.id, "a.bin", Box::new(Cursor::new(vec![1; 5])), 10)
        .await
        .unwrap_err();
    assert!(
        matches!(err.downcast_ref(), Some(AssetError::SizeMismatch { .. })),
        "{err:#}"
    );

    fake.fail_next_upload_502();
    let before = fake
        .requests()
        .iter()
        .filter(|r| r.path.ends_with("/assets") && r.method == "POST")
        .count();
    forge
        .upload_asset(release.id, "b.bin", Box::new(Cursor::new(vec![1; 5])), 5)
        .await
        .unwrap_err();
    let after = fake
        .requests()
        .iter()
        .filter(|r| r.path.ends_with("/assets") && r.method == "POST")
        .count();
    assert_eq!(after - before, 1, "a streamed upload was sent twice");
    assert!(fake.assets().is_empty());
}
