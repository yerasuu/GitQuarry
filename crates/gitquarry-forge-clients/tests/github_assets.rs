//! Release asset transfers over GitHub (kb #525) against `FakeGitHub`:
//! streaming upload to the uploads tree, download through a redirect to a
//! signed URL on a second host, the redirect rule, and every check that
//! must leave nothing behind.

use gitquarry_forge_clients::github::GitHubForge;
use gitquarry_forge_clients::{AssetError, DeleteOutcome, Pacing, ReleaseApi, ReleaseFields, RemoteAsset};
use gitquarry_test_support::fake_github::FakeGitHub;
use gitquarry_test_support::git;
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

fn quick_pacing() -> Pacing {
    Pacing {
        min_write_gap: Duration::ZERO,
        max_attempts: 2,
        max_inline_wait: Duration::from_secs(5),
    }
}

/// A fake forge with one release on tag `v1`, and a client for it that
/// may follow the fake's loopback redirects.
async fn forge_with_release() -> (FakeGitHub, GitHubForge, u64) {
    let fake = FakeGitHub::start("acme", "demo").await;
    let tree = git(&fake.git_dir, &["mktree"]).await;
    let commit = git(&fake.git_dir, &["commit-tree", &tree, "-m", "init"]).await;
    git(&fake.git_dir, &["tag", "v1", &commit]).await;
    let forge = GitHubForge::with_pacing(&fake.repo_url("acme", "demo"), &fake.token, quick_pacing())
        .unwrap()
        .allow_loopback_asset_redirects_for_tests();
    let fields = ReleaseFields {
        title: "one".to_string(),
        ..ReleaseFields::default()
    };
    let release = forge.create_release("v1", &fields).await.unwrap();
    (fake, forge, release.id)
}

/// Several read chunks' worth, so streaming and hashing span chunks.
fn payload() -> Vec<u8> {
    (0..200_000u32).map(|i| (i % 251) as u8).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

async fn upload(forge: &GitHubForge, release: u64, name: &str, data: &[u8]) -> anyhow::Result<RemoteAsset> {
    let size = data.len() as u64;
    forge
        .upload_asset(release, name, Box::new(Cursor::new(data.to_vec())), size)
        .await
}

fn asset_error(err: &anyhow::Error) -> &AssetError {
    err.downcast_ref::<AssetError>()
        .unwrap_or_else(|| panic!("expected an AssetError, got {err:#}"))
}

fn assert_empty(dir: &Path) {
    let left: Vec<_> = std::fs::read_dir(dir).unwrap().collect();
    assert!(left.is_empty(), "scratch not cleaned: {left:?}");
}

/// The text of an error must carry neither the token nor the signed
/// query of the CDN URL.
fn assert_no_secrets(fake: &FakeGitHub, err: &anyhow::Error) {
    let text = format!("{err:#} {err:?}");
    assert!(!text.contains(&fake.token), "token leaked: {text}");
    assert!(!text.contains("X-Amz-Signature"), "signed query leaked: {text}");
}

#[tokio::test]
async fn an_asset_round_trips_and_the_cdn_never_sees_the_token() {
    let (fake, forge, release) = forge_with_release().await;
    let data = payload();

    let uploaded = upload(&forge, release, "tool v1.tar.gz", &data).await.unwrap();
    assert_eq!(uploaded.name, "tool v1.tar.gz");
    assert_eq!(uploaded.size, data.len() as u64);
    assert_eq!(uploaded.sha256.as_deref(), Some(sha256_hex(&data).as_str()));
    assert_eq!(fake.assets()[0].body, data);
    let post = fake
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path.contains("/assets"))
        .unwrap();
    assert_eq!(
        post.path,
        format!("/api/uploads/repos/acme/demo/releases/{release}/assets")
    );
    assert_eq!(post.headers["authorization"], format!("Bearer {}", fake.token));
    assert_eq!(post.headers["content-length"], data.len().to_string());

    let scratch = tempfile::tempdir().unwrap();
    let got = forge.download_asset(&uploaded, scratch.path()).await.unwrap();
    assert_eq!(std::fs::read(got.path()).unwrap(), data);
    assert_eq!(got.size, data.len() as u64);
    assert_eq!(got.sha256, sha256_hex(&data));
    let private = got.path().parent().unwrap();
    assert_eq!(private.parent().unwrap(), scratch.path());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(private).unwrap().permissions().mode() & 0o777, 0o700);
    }

    let requests = fake.requests();
    let api = requests
        .iter()
        .rfind(|r| r.method == "GET" && r.path.ends_with(&format!("/releases/assets/{}", uploaded.id)))
        .unwrap();
    assert_eq!(api.headers["accept"], "application/octet-stream");
    assert!(api.headers.contains_key("authorization"));
    let cdn = requests.iter().rfind(|r| r.method == "DOWNLOAD").unwrap();
    assert_eq!(cdn.query, fake.signed_query());
    assert!(!cdn.headers.contains_key("authorization"), "token sent to the CDN");

    drop(got);
    assert_empty(scratch.path());
}

#[tokio::test]
async fn three_redirects_are_followed_and_a_fourth_is_refused() {
    let (fake, forge, release) = forge_with_release().await;
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    let scratch = tempfile::tempdir().unwrap();

    fake.download_hops(2);
    let got = forge.download_asset(&uploaded, scratch.path()).await.unwrap();
    assert_eq!(std::fs::read(got.path()).unwrap(), b"hello");
    drop(got);

    fake.download_hops(3);
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(err.to_string().contains("redirected more than 3 times"), "{err:#}");
    assert_no_secrets(&fake, &err);
    assert!(
        fake.requests()
            .iter()
            .filter(|r| r.method == "DOWNLOAD")
            .all(|r| !r.headers.contains_key("authorization"))
    );
    assert_empty(scratch.path());
}

#[tokio::test]
async fn redirects_outside_the_rule_are_refused_before_any_request() {
    let (fake, forge, release) = forge_with_release().await;
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    let scratch = tempfile::tempdir().unwrap();
    for (location, why) in [
        ("http://cdn.example.com/a?X-Amz-Signature=s", "not https"),
        ("ftp://cdn.example.com/a", "not https"),
        ("https://10.0.0.7/a?X-Amz-Signature=s", "not a DNS name"),
        ("https://[fd00::1]/a", "not a DNS name"),
        ("https://localhost/a", "a local name"),
        ("https://cdn.example.com:8443/a", "not the default port"),
        ("https://user:pw@cdn.example.com/a", "carries credentials"),
    ] {
        fake.redirect_override(Some(location));
        let before = fake.requests().len();
        let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
        assert!(err.to_string().contains(why), "{location}: {err:#}");
        assert_no_secrets(&fake, &err);
        assert_eq!(fake.requests().len(), before + 1, "{location}: followed");
        assert_empty(scratch.path());
    }
}

#[tokio::test]
async fn a_plain_http_cdn_is_refused_without_the_test_switch() {
    let (fake, _, release) = forge_with_release().await;
    let strict = GitHubForge::with_pacing(&fake.repo_url("acme", "demo"), &fake.token, quick_pacing()).unwrap();
    let uploaded = upload(&strict, release, "a.bin", b"hello").await.unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let err = strict.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(err.to_string().contains("not https"), "{err:#}");
    assert_no_secrets(&fake, &err);
    assert!(fake.requests().iter().all(|r| r.method != "DOWNLOAD"));
}

#[tokio::test]
async fn a_cdn_refusal_names_no_signed_query() {
    let (fake, forge, release) = forge_with_release().await;
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let forged = format!(
        "{}/releases/assets/{}?X-Amz-Signature=forged-secret",
        fake.download_base, uploaded.id
    );
    fake.redirect_override(Some(&forged));
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(err.to_string().contains("403"), "{err:#}");
    assert!(!format!("{err:#}").contains("forged-secret"));
    assert_no_secrets(&fake, &err);
    assert_empty(scratch.path());
}

#[tokio::test]
async fn downloads_that_break_size_or_digest_leave_nothing_behind() {
    let (fake, forge, release) = forge_with_release().await;
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    let scratch = tempfile::tempdir().unwrap();

    fake.download_override(Some(b"hello, and then some more"));
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(
        matches!(asset_error(&err), AssetError::TooLarge { limit: 5 }),
        "{err:#}"
    );
    assert_empty(scratch.path());

    fake.download_override(Some(b"hell"));
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(
        matches!(asset_error(&err), AssetError::SizeMismatch { expected: 5, actual: 4 }),
        "{err:#}"
    );
    assert!(!format!("{err:#}").contains('4'), "body length in the message: {err:#}");
    assert_empty(scratch.path());

    fake.download_override(Some(b"jello"));
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    match asset_error(&err) {
        AssetError::DigestMismatch { asset_id, expected, .. } => {
            assert_eq!(*asset_id, uploaded.id);
            assert_eq!(expected, &sha256_hex(b"hello"));
        }
        other => panic!("expected a digest mismatch, got {other:?}"),
    }
    assert_empty(scratch.path());

    // Without a digest from the forge, only the size is checked.
    fake.download_override(None);
    let undigested = RemoteAsset {
        sha256: None,
        ..uploaded
    };
    let got = forge.download_asset(&undigested, scratch.path()).await.unwrap();
    assert_eq!(got.sha256, sha256_hex(b"hello"));
}

#[tokio::test]
async fn an_upload_whose_digest_the_forge_misreports_is_flagged_with_its_id() {
    let (fake, forge, release) = forge_with_release().await;
    fake.misreport_digest(true);
    let err = upload(&forge, release, "a.bin", b"hello").await.unwrap_err();
    match asset_error(&err) {
        AssetError::DigestMismatch { asset_id, actual, .. } => {
            assert_eq!(*asset_id, fake.assets()[0].id);
            assert_eq!(actual, &sha256_hex(b"hello"));
        }
        other => panic!("expected a digest mismatch, got {other:?}"),
    }
}

#[tokio::test]
async fn an_upload_source_of_the_wrong_length_is_refused() {
    let (fake, forge, release) = forge_with_release().await;
    let short = forge
        .upload_asset(release, "short.bin", Box::new(Cursor::new(b"abc".to_vec())), 5)
        .await
        .unwrap_err();
    assert!(
        matches!(asset_error(&short), AssetError::SizeMismatch { expected: 5, actual: 3 }),
        "{short:#}"
    );
    let long = forge
        .upload_asset(release, "long.bin", Box::new(Cursor::new(b"abcdefgh".to_vec())), 5)
        .await
        .unwrap_err();
    assert!(
        matches!(asset_error(&long), AssetError::SizeMismatch { expected: 5, .. }),
        "{long:#}"
    );
    assert!(fake.assets().is_empty());
}

#[tokio::test]
async fn invalid_names_and_oversized_assets_never_reach_the_forge() {
    let (fake, forge, release) = forge_with_release().await;
    let before = fake.requests().len();
    let long = "x".repeat(256);
    for name in ["", ".", "..", "a/b", "a\\b", "a\nb", "a\u{7f}b", long.as_str()] {
        let err = upload(&forge, release, name, b"x").await.unwrap_err();
        assert!(
            matches!(asset_error(&err), AssetError::InvalidName(_)),
            "{name:?}: {err:#}"
        );
    }
    let huge = gitquarry_forge_clients::MAX_ASSET_BYTES + 1;
    let err = forge
        .upload_asset(release, "huge.bin", Box::new(Cursor::new(Vec::new())), huge)
        .await
        .unwrap_err();
    assert!(matches!(asset_error(&err), AssetError::TooLarge { .. }), "{err:#}");
    let listed = RemoteAsset {
        id: 1,
        name: "huge.bin".to_string(),
        size: huge,
        sha256: None,
        state: "uploaded".to_string(),
    };
    let scratch = tempfile::tempdir().unwrap();
    let err = forge.download_asset(&listed, scratch.path()).await.unwrap_err();
    assert!(matches!(asset_error(&err), AssetError::TooLarge { .. }), "{err:#}");
    assert_eq!(fake.requests().len(), before);
}

#[tokio::test]
async fn deleting_an_asset_reports_gone_and_immutable() {
    let (fake, forge, release) = forge_with_release().await;
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    fake.immutable(true);
    assert_eq!(forge.delete_asset(uploaded.id).await.unwrap(), DeleteOutcome::Immutable);
    fake.immutable(false);
    assert_eq!(forge.delete_asset(uploaded.id).await.unwrap(), DeleteOutcome::Deleted);
    assert_eq!(forge.delete_asset(uploaded.id).await.unwrap(), DeleteOutcome::Gone);
    assert!(fake.assets().is_empty());
}
