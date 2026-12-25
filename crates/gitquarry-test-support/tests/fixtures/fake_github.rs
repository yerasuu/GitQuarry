//! Tests for the FakeGitHub fixture itself: if the stand-in forge drifts
//! from what github.com answers, every client and sync test built on it
//! lies. Kept in the same crate so `cargo test -p gitquarry-test-support`
//! guards the fixture the other suites depend on.

use gitquarry_test_support::fake_github::FakeGitHub;

use axum::http::header;

/// A clone, a push and a fetch through the fake's git smart-HTTP end: the
/// bare repo behind it takes a real receive-pack.
#[tokio::test]
async fn git_clone_and_push_through_the_fake() {
    let forge = FakeGitHub::start("octocat", "hello").await;
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("README.md", "hi")], "first").await;
    gitquarry_test_support::git(
        work.path(),
        &["remote", "add", "forge", &forge.repo_url("octocat", "hello")],
    )
    .await;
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
    assert!(
        pushed
            .iter()
            .any(|r| r.path.ends_with("/info/refs") && r.query.contains("git-upload-pack"))
    );
    assert!(
        pushed
            .iter()
            .any(|r| r.method == "POST" && r.path.contains("git-receive-pack"))
    );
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
    let auth = format!("Bearer {}", forge.token);

    let missing = client
        .post(&releases)
        .header(header::AUTHORIZATION, &auth)
        .json(&serde_json::json!({"tag_name": "v1.0.0", "name": "one"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status().as_u16(), 422);
    assert!(missing.text().await.unwrap().contains("tag_name"));

    forge.create_tags(&["v1.0.0"]).await;
    let created: serde_json::Value = client
        .post(&releases)
        .header(header::AUTHORIZATION, &auth)
        .json(&serde_json::json!({"tag_name": "v1.0.0", "name": "one", "body": "first"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["tag_name"], "v1.0.0");
    let id = created["id"].as_u64().unwrap();

    let listed: Vec<serde_json::Value> = client
        .get(&releases)
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);

    let patched: serde_json::Value = client
        .patch(format!("{releases}/{id}"))
        .header(header::AUTHORIZATION, &auth)
        .json(&serde_json::json!({"body": "edited"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(patched["body"], "edited");

    let deleted = client
        .delete(format!("{releases}/{id}"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status().as_u16(), 204);
    assert!(forge.releases().is_empty());

    forge.limit_next(30);
    let limited = client.get(&releases).send().await.unwrap();
    assert_eq!(limited.status().as_u16(), 429);
    assert_eq!(limited.headers()["retry-after"], "30");
    assert_eq!(limited.headers()["x-ratelimit-remaining"], "0");
}

/// Assets: upload with Content-Length and digest, a duplicate name 422,
/// download via a 302 to the second host, deletion, a staged 502, and the
/// immutable release refusing deletion with 422.
#[tokio::test]
async fn release_assets_uploads_downloads_and_immutability() {
    let forge = FakeGitHub::start("octocat", "hello").await;
    let api = forge.api_url("octocat", "hello");
    forge.create_tags(&["v1.0.0"]).await;
    let client = reqwest::Client::builder().build().unwrap();
    let auth = format!("Bearer {}", forge.token);
    let created: serde_json::Value = client
        .post(format!("{api}/releases"))
        .header(header::AUTHORIZATION, &auth)
        .json(&serde_json::json!({"tag_name": "v1.0.0", "name": "one"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rel = created["id"].as_u64().unwrap();
    let uploads = forge.uploads_url("octocat", "hello");

    // Staged 502 first; the retry then lands.
    forge.fail_next_upload_502();
    let failed = client
        .post(format!("{uploads}/releases/{rel}/assets?name=pkg.zip"))
        .header(header::AUTHORIZATION, &auth)
        .header(header::CONTENT_LENGTH, 5)
        .body(b"data!".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status().as_u16(), 502);

    let uploaded: serde_json::Value = client
        .post(format!("{uploads}/releases/{rel}/assets?name=pkg.zip"))
        .header(header::AUTHORIZATION, &auth)
        .header(header::CONTENT_LENGTH, 5)
        .body(b"data!".to_vec())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let asset_id = uploaded["id"].as_u64().unwrap();
    let expected_digest = {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        h.update(b"data!");
        let d: [u8; 32] = h.finalize().into();
        d.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    assert_eq!(uploaded["digest"], format!("sha256:{expected_digest}"));

    // Duplicate name is refused.
    let dup = client
        .post(format!("{uploads}/releases/{rel}/assets?name=pkg.zip"))
        .header(header::AUTHORIZATION, &auth)
        .header(header::CONTENT_LENGTH, 5)
        .body(b"data!".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status().as_u16(), 422);
    assert!(dup.text().await.unwrap().contains("already_exists"));

    // Download follows a 302 to a signed URL on the second host and
    // brings the bytes back; reqwest drops the token on the host change.
    let download = client
        .get(format!("{api}/releases/assets/{asset_id}"))
        .header(header::AUTHORIZATION, &auth)
        .header(header::ACCEPT, "application/octet-stream")
        .send()
        .await
        .unwrap();
    assert_eq!(download.status().as_u16(), 200);
    assert_eq!(download.bytes().await.unwrap(), &b"data!"[..]);
    let fetched = forge.requests().into_iter().rfind(|r| r.method == "DOWNLOAD").unwrap();
    assert_eq!(fetched.query, forge.signed_query());
    assert!(!fetched.headers.contains_key("authorization"));

    // The signed URL refuses a request that also carries the token, and
    // one without the signature.
    let signed = format!(
        "{}/releases/assets/{asset_id}?{}",
        forge.download_base,
        forge.signed_query()
    );
    let doubled = client
        .get(&signed)
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(doubled.status().as_u16(), 400);
    let unsigned = client
        .get(format!("{}/releases/assets/{asset_id}", forge.download_base))
        .send()
        .await
        .unwrap();
    assert_eq!(unsigned.status().as_u16(), 403);

    // Immutable: asset deletion and release deletion both answer 422.
    forge.immutable(true);
    let rm = client
        .delete(format!("{api}/releases/{rel}/assets/{asset_id}"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(rm.status().as_u16(), 422);
    let rm_rel = client
        .delete(format!("{api}/releases/{rel}"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(rm_rel.status().as_u16(), 422);
    forge.immutable(false);

    // Deletion works once immutability is off.
    let rm = client
        .delete(format!("{api}/releases/{rel}/assets/{asset_id}"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(rm.status().as_u16(), 204);
    assert!(forge.assets().is_empty());
}

/// Auth: every REST request needs the bearer token; missing or wrong is
/// 401 with GitHub's message, and the git smart-HTTP end is untouched.
#[tokio::test]
async fn api_requires_bearer_token() {
    let forge = FakeGitHub::start("octocat", "hello").await;
    let api = forge.api_url("octocat", "hello");
    let client = reqwest::Client::new();

    let anon = client.get(format!("{api}/releases")).send().await.unwrap();
    assert_eq!(anon.status().as_u16(), 401);
    assert!(anon.text().await.unwrap().contains("Requires authentication"));

    let wrong = client
        .get(format!("{api}/releases"))
        .header(header::AUTHORIZATION, "Bearer nope")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status().as_u16(), 401);

    let good = client
        .get(format!("{api}/releases"))
        .header(header::AUTHORIZATION, format!("Bearer {}", forge.token))
        .send()
        .await
        .unwrap();
    assert_eq!(good.status().as_u16(), 200);
}

/// Tags: releases/tags/{tag} finds a published release, 404s a tag with
/// no release, git/ref/tags/{tag} reads the real repo's tags (a tag pushed
/// over git is visible without any knob), and the Link header on a
/// paginated list carries an absolute, followable URL.
#[tokio::test]
async fn release_by_tag_ref_endpoint_and_link_following() {
    let forge = FakeGitHub::start("octocat", "hello").await;
    let api = forge.api_url("octocat", "hello");
    let auth = format!("Bearer {}", forge.token);
    let client = reqwest::Client::new();

    // Two tags exist in the real repo. A bare repo has no commit yet, so
    // make one with plumbing and tag it — the same way a pushed tag would
    // come to exist.
    let git_dir = &forge.git_dir;
    // The empty tree hash is a well-known constant; no blob needed.
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let commit = gitquarry_test_support::git(git_dir, &["commit-tree", tree, "-m", "seed"]).await;
    gitquarry_test_support::git(git_dir, &["branch", "main", &commit]).await;
    for tag in ["v1.0.0", "v1.0.1"] {
        gitquarry_test_support::git(git_dir, &["tag", tag, &commit]).await;
    }
    let auth_hdr = auth.clone();
    for tag in ["v1.0.0"] {
        let created = client
            .post(format!("{api}/releases"))
            .header(header::AUTHORIZATION, &auth_hdr)
            .json(&serde_json::json!({"tag_name": tag, "name": "one"}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status().as_u16(), 201, "tag {tag} exists in the repo");
    }

    // By tag: found, and 404 for a tag with no release yet.
    let by_tag = client
        .get(format!("{api}/releases/tags/v1.0.0"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(by_tag.status().as_u16(), 200);
    let by_missing = client
        .get(format!("{api}/releases/tags/v1.0.1"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(by_missing.status().as_u16(), 404);

    // The ref endpoint sees the real repo's tags without any staging.
    let ref_ok = client
        .get(format!("{api}/git/ref/tags/v1.0.1"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(ref_ok.status().as_u16(), 200);
    let ref_missing = client
        .get(format!("{api}/git/ref/tags/nope"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(ref_missing.status().as_u16(), 404);

    // Pagination: 31 releases; the Link header names an absolute URL the
    // client follows to page 2 without building anything itself.
    for i in 1..=31u32 {
        let tag = format!("bulk-{i}");
        gitquarry_test_support::git(git_dir, &["tag", &tag, commit.as_str()]).await;
        let made = client
            .post(format!("{api}/releases"))
            .header(header::AUTHORIZATION, &auth)
            .json(&serde_json::json!({"tag_name": tag, "name": tag}))
            .send()
            .await
            .unwrap();
        assert_eq!(made.status().as_u16(), 201);
    }
    let page1 = client
        .get(format!("{api}/releases?per_page=30"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    let link = page1.headers()[header::LINK].to_str().unwrap().to_string();
    assert!(link.contains("rel=\"next\"") && link.starts_with('<'), "Link: {link}");
    let next_url = link
        .split('<')
        .nth(1)
        .and_then(|s| s.split('>').next())
        .unwrap()
        .to_string();
    let page2 = client
        .get(next_url)
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(page2.status().as_u16(), 200);
    let got: Vec<serde_json::Value> = page2.json().await.unwrap();
    assert!(!got.is_empty() && got.len() <= 30);
}

/// Conditional list: a second GET presenting the ETag of the first comes
/// back 304 with no body; a stale ETag is 200. The if-none-match the
/// client sent is visible in the request record.
#[tokio::test]
async fn conditional_list_answers_304_and_records_headers() {
    let forge = FakeGitHub::start("octocat", "hello").await;
    let api = forge.api_url("octocat", "hello");
    let auth = format!("Bearer {}", forge.token);
    let client = reqwest::Client::new();

    let first = client
        .get(format!("{api}/releases"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status().as_u16(), 200);
    let etag = first.headers()[header::ETAG].to_str().unwrap().to_string();

    let re = client
        .get(format!("{api}/releases"))
        .header(header::AUTHORIZATION, &auth)
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(re.status().as_u16(), 304);
    assert_eq!(re.content_length(), Some(0));

    // A stale tag is served normally.
    let stale = client
        .get(format!("{api}/releases"))
        .header(header::AUTHORIZATION, &auth)
        .header(header::IF_NONE_MATCH, "W/\"old\"")
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status().as_u16(), 200);

    // The recorded requests carry the lower-cased headers.
    let conditional = forge
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET" && r.path.ends_with("/releases"))
        .collect::<Vec<_>>();
    let conditional = conditional.last().unwrap();
    assert_eq!(
        conditional.headers.get("if-none-match").map(String::as_str),
        Some("W/\"old\"")
    );
    assert_eq!(
        conditional.headers.get("authorization").map(String::as_str),
        Some(auth.as_str())
    );
}

/// The 403 knob carries GitHub's exhausted-quota headers, and the 429
/// knob's x-ratelimit-reset is an epoch second, not a relative count.
#[tokio::test]
async fn forbidden_and_rate_limit_knob_headers() {
    let forge = FakeGitHub::start("octocat", "hello").await;
    let api = forge.api_url("octocat", "hello");
    let auth = format!("Bearer {}", forge.token);
    let client = reqwest::Client::new();

    forge.forbid(true);
    let got = client
        .get(format!("{api}/releases"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(got.status().as_u16(), 403);
    assert_eq!(got.headers()["x-ratelimit-remaining"], "0");
    let reset: u64 = got.headers()["x-ratelimit-reset"].to_str().unwrap().parse().unwrap();
    assert!(
        reset
            > std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
    );
    forge.forbid(false);

    forge.limit_next(30);
    let limited = client
        .get(format!("{api}/releases"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status().as_u16(), 429);
    let reset: u64 = limited.headers()["x-ratelimit-reset"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        reset
            > std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        "reset must be an epoch second"
    );
}

/// The /pulls surface: list sorted newest-updated-first, create, patch,
/// merge, and issue comments listed and posted — the verbs GitHubForge
/// speaks.
#[tokio::test]
async fn pulls_and_issue_comments_endpoints() {
    let forge = FakeGitHub::start("octocat", "hello").await;
    let api = forge.api_url("octocat", "hello");
    let auth = format!("Bearer {}", forge.token);
    let client = reqwest::Client::new();

    forge.add_pull(serde_json::json!({
        "title": "old", "state": "merged", "merged": true,
        "user": {"login": "octo"}, "head": {"ref": "a"}, "base": {"ref": "main"},
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
    }));
    forge.add_pull(serde_json::json!({
        "title": "newer", "state": "open",
        "user": {"login": "octo"}, "head": {"ref": "b"}, "base": {"ref": "main"},
        "created_at": "2026-02-01T00:00:00Z", "updated_at": "2026-02-02T00:00:00Z",
    }));

    let listed: Vec<serde_json::Value> = client
        .get(format!("{api}/pulls?state=all&sort=updated&direction=desc"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["title"], "newer", "newest-updated first");

    // Create, patch, merge via the client-shaped verbs.
    let created: serde_json::Value = client
        .post(format!("{api}/pulls"))
        .header(header::AUTHORIZATION, &auth)
        .json(&serde_json::json!({"title": "third", "body": "", "head": "c", "base": "main"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let n = created["number"].as_u64().unwrap();

    client
        .patch(format!("{api}/pulls/{n}"))
        .header(header::AUTHORIZATION, &auth)
        .json(&serde_json::json!({"state": "closed"}))
        .send()
        .await
        .unwrap();
    let merged = client
        .put(format!("{api}/pulls/{n}/merge"))
        .header(header::AUTHORIZATION, &auth)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(merged.status().as_u16(), 200);
    let got: serde_json::Value = client
        .get(format!("{api}/pulls/{n}"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["merged"], true);

    // Comments: post one, list two (one staged, one posted).
    forge.add_comment(1, "someone", "staged note");
    let posted: serde_json::Value = client
        .post(format!("{api}/issues/1/comments"))
        .header(header::AUTHORIZATION, &auth)
        .json(&serde_json::json!({"body": "posted note"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(posted["body"], "posted note");
    let comments: Vec<serde_json::Value> = client
        .get(format!("{api}/issues/1/comments"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(comments.len(), 2);
}

/// Release JSON carries GitHub's defaults, drafts are invisible by tag, a PATCH
/// applies every editable field (null included), `per_page` and `page` page the
/// list with a full `Link`, and a tag holding `/` resolves through its `%2F`.
#[tokio::test]
async fn release_json_defaults_patch_pagination_and_slash_tags() {
    let forge = FakeGitHub::start("octocat", "hello").await;
    let api = forge.api_url("octocat", "hello");
    forge.create_tags(&["release/v1", "v2", "v3"]).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", forge.token);
    let send = |req: reqwest::RequestBuilder| {
        let auth = auth.clone();
        async move { req.header(header::AUTHORIZATION, auth).send().await.unwrap() }
    };

    let created: serde_json::Value = send(
        client
            .post(format!("{api}/releases"))
            .json(&serde_json::json!({"tag_name": "release/v1"})),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(created["assets"], serde_json::json!([]));
    assert_eq!(created["draft"], false);
    assert_eq!(created["prerelease"], false);
    assert!(created["name"].is_null() && created["body"].is_null());
    assert!(created["created_at"].is_string() && created["published_at"].is_string());
    let id = created["id"].as_u64().unwrap();

    let by_tag = send(client.get(format!("{api}/releases/tags/release%2Fv1"))).await;
    assert_eq!(by_tag.status().as_u16(), 200);

    let patched: serde_json::Value = send(
        client
            .patch(format!("{api}/releases/{id}"))
            .json(&serde_json::json!({"name": "one", "body": "b", "draft": true, "prerelease": true})),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(
        (patched["draft"].clone(), patched["prerelease"].clone()),
        (true.into(), true.into())
    );
    let hidden = send(client.get(format!("{api}/releases/tags/release%2Fv1"))).await;
    assert_eq!(hidden.status().as_u16(), 404, "a draft was served by tag");

    let nulled: serde_json::Value = send(
        client
            .patch(format!("{api}/releases/{id}"))
            .json(&serde_json::json!({"name": null, "body": null, "draft": false})),
    )
    .await
    .json()
    .await
    .unwrap();
    assert!(nulled["name"].is_null() && nulled["body"].is_null());
    assert!(nulled["published_at"].is_string());

    for tag in ["v2", "v3"] {
        send(
            client
                .post(format!("{api}/releases"))
                .json(&serde_json::json!({"tag_name": tag})),
        )
        .await
        .error_for_status()
        .unwrap();
    }
    let page = send(client.get(format!("{api}/releases?per_page=2&page=2"))).await;
    let link = page.headers()["link"].to_str().unwrap().to_string();
    assert!(link.contains("page=1&per_page=2>; rel=\"first\""), "{link}");
    assert!(link.contains("page=1&per_page=2>; rel=\"prev\""), "{link}");
    assert!(!link.contains("rel=\"next\""), "{link}");
    let rows: Vec<serde_json::Value> = page.json().await.unwrap();
    assert_eq!(rows.len(), 1);
    let first = send(client.get(format!("{api}/releases?per_page=2"))).await;
    assert!(
        first.headers()["link"]
            .to_str()
            .unwrap()
            .contains("page=2&per_page=2>; rel=\"next\"")
    );
}
