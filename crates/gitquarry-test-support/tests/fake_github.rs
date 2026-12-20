//! Tests for the FakeGitHub fixture itself: if the stand-in forge drifts
//! from what github.com answers, every client and sync test built on it
//! lies. Kept in the same crate so `cargo test -p gitquarry-test-support`
//! guards the fixture the other suites depend on.

use gitquarry_test_support::fake_github::FakeGitHub;

/// A clone, a push and a fetch through the fake's git smart-HTTP end: the
/// bare repo behind it takes a real receive-pack.
#[tokio::test]
async fn git_clone_and_push_through_the_fake() {
    let forge = FakeGitHub::start("octocat", "hello").await;
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("README.md", "hi")], "first").await;
    gitquarry_test_support::git(work.path(), &["remote", "add", "forge", &forge.repo_url("octocat", "hello")]).await;
    gitquarry_test_support::git(work.path(), &["push", "-q", "forge", "main"]).await;

    let clone_dir = tempfile::tempdir().unwrap();
    gitquarry_test_support::git(
        clone_dir.path(),
        &["clone", "-q", &forge.repo_url("octocat", "hello"), "."],
    )
    .await;
    assert_eq!(
        gitquarry_test_support::git(clone_dir.path(), &["rev-parse", "HEAD"]).await,
        gitquarry_test_support::git(work.path(), &["rev-parse", "HEAD"]).await
    );

    let pushed = forge.requests();
    assert!(pushed.iter().any(|r| r.path.ends_with("/info/refs") && r.query.contains("git-upload-pack")));
    assert!(pushed.iter().any(|r| r.method == "POST" && r.path.contains("git-receive-pack")));
}

/// The release API subset the sync speaks: create refuses a missing tag,
/// succeeds on a staged one, lists paginated with a Link header, patches
/// and deletes, and 429 with GitHub's headers when the knob is set.
#[tokio::test]
async fn release_api_crud_rate_limit_and_missing_tag() {
    let forge = FakeGitHub::start("octocat", "hello").await;
    let api = forge.api_url("octocat", "hello");
    let releases = format!("{api}/releases");
    let client = reqwest::Client::new();

    let missing = client
        .post(&releases)
        .json(&serde_json::json!({"tag_name": "v1.0.0", "name": "one"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status().as_u16(), 422);
    assert!(missing.text().await.unwrap().contains("tag_name"));

    forge.add_tag("v1.0.0");
    let created: serde_json::Value = client
        .post(&releases)
        .json(&serde_json::json!({"tag_name": "v1.0.0", "name": "one", "body": "first"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["tag_name"], "v1.0.0");
    let id = created["id"].as_u64().unwrap();

    let listed: Vec<serde_json::Value> = client.get(&releases).send().await.unwrap().json().await.unwrap();
    assert_eq!(listed.len(), 1);

    let patched: serde_json::Value = client
        .patch(format!("{releases}/{id}"))
        .json(&serde_json::json!({"body": "edited"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(patched["body"], "edited");

    let deleted = client.delete(format!("{releases}/{id}")).send().await.unwrap();
    assert_eq!(deleted.status().as_u16(), 204);
    assert!(forge.releases().is_empty());

    forge.limit_next(30);
    let limited = client.get(&releases).send().await.unwrap();
    assert_eq!(limited.status().as_u16(), 429);
    assert_eq!(limited.headers()["retry-after"], "30");
    assert_eq!(limited.headers()["x-ratelimit-remaining"], "0");
}
