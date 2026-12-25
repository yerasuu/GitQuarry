//! Release asset transfers over GitHub (kb #525) against `FakeGitHub`:
//! streaming upload to the uploads tree, download through a redirect to a
//! signed URL on a second host, the redirect rule, and every check that
//! must leave nothing behind.
//!
//! Redirect targets resolve through [`Names`], never the system resolver:
//! `cdn.fake.invalid` is the fake's download host on 127.0.0.1, which the
//! test forge's policy vouches for as an operator's own network would be.

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use gitquarry_forge_clients::github::GitHubForge;
use gitquarry_forge_clients::{
    AssetError, Cidr, DeleteOutcome, ForgeApi, ForgeError, Pacing, RedirectPolicy, ReleaseApi, ReleaseFields,
    RemoteAsset, Resolver,
};
use gitquarry_test_support::fake_github::FakeGitHub;
use gitquarry_test_support::git;
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::net::IpAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, ReadBuf};

const CDN: &str = "cdn.fake.invalid";

/// Resolves [`CDN`] to whatever it was last set to, and every other name
/// to nothing; counts the lookups.
struct Names {
    cdn: RwLock<Vec<IpAddr>>,
    lookups: AtomicUsize,
}

impl Names {
    fn new() -> Arc<Self> {
        Arc::new(Names {
            cdn: RwLock::new(vec!["127.0.0.1".parse().unwrap()]),
            lookups: AtomicUsize::new(0),
        })
    }

    fn set(&self, ips: &[&str]) {
        *self.cdn.write().unwrap() = ips.iter().map(|ip| ip.parse().unwrap()).collect();
    }
}

#[async_trait::async_trait]
impl Resolver for Names {
    async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        if host == CDN {
            return Ok(self.cdn.read().unwrap().clone());
        }
        Err(std::io::Error::new(std::io::ErrorKind::NotFound, "unknown test name"))
    }
}

fn policy(names: &Arc<Names>, cidrs: &[&str]) -> RedirectPolicy {
    let cidrs: Vec<Cidr> = cidrs.iter().map(|c| c.parse().unwrap()).collect();
    RedirectPolicy::new(Arc::clone(names) as Arc<dyn Resolver>, cidrs)
}

fn forge_for(fake: &FakeGitHub, policy: RedirectPolicy) -> GitHubForge {
    GitHubForge::with_pacing(&fake.repo_url("acme", "demo"), &fake.token, quick_pacing())
        .unwrap()
        .with_asset_redirects(policy)
}

/// The fake's signed download URL for `asset`, on `host` instead of its
/// 127.0.0.1 literal.
fn cdn_url(fake: &FakeGitHub, scheme: &str, host: &str, asset: u64) -> String {
    let port = fake.download_base.rsplit_once(':').unwrap().1;
    format!(
        "{scheme}://{host}:{port}/releases/assets/{asset}?{}",
        fake.signed_query()
    )
}

fn quick_pacing() -> Pacing {
    Pacing {
        min_write_gap: Duration::ZERO,
        max_attempts: 2,
        max_inline_wait: Duration::from_secs(5),
    }
}

/// A fake forge with one release on tag `v1`, and a client for it whose
/// policy vouches for 127.0.0.1, where the fake's download host listens.
async fn forge_with_release() -> (FakeGitHub, GitHubForge, u64) {
    let fake = FakeGitHub::start("acme", "demo").await;
    let tree = git(&fake.git_dir, &["mktree"]).await;
    let commit = git(&fake.git_dir, &["commit-tree", &tree, "-m", "init"]).await;
    git(&fake.git_dir, &["tag", "v1", &commit]).await;
    let forge = forge_for(&fake, policy(&Names::new(), &["127.0.0.1/32"]));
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
    let names = Names::new();
    let forge = forge_for(&fake, policy(&names, &[]));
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
    assert_eq!(
        names.lookups.load(Ordering::SeqCst),
        0,
        "resolved a name already refused"
    );
}

#[tokio::test]
async fn a_plain_http_cdn_is_refused_by_the_default_policy() {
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

/// A CDN's rate limit, or its long wait, holds the mirror as the API's does
/// (#1069).
#[tokio::test]
async fn a_cdn_that_names_a_wait_holds_the_mirror_off() {
    let (fake, forge, release) = forge_with_release().await;
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    let scratch = tempfile::tempdir().unwrap();

    for (status, retry_after, at_least, at_most) in [
        (429, Some("1"), 0, 1),
        (429, Some("3600"), 3500, 3600),
        (429, None, 30, 3600),
        (503, Some("3600"), 3500, 3600),
        (503, Some("999999"), 3600, 24 * 3600),
    ] {
        let location = refusing_cdn(status, retry_after).await;
        fake.redirect_override(Some(&location));

        let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();

        let Some(ForgeError::RateLimited { until }) = err.downcast_ref::<ForgeError>() else {
            panic!("{status} {retry_after:?}: {err:#}");
        };
        let wait = until.duration_since(SystemTime::now()).unwrap_or_default().as_secs();
        assert!((at_least..=at_most).contains(&wait), "{status} {retry_after:?}: {wait}");
    }

    // Within the budget, a server error holds nothing, as on the API.
    fake.redirect_override(Some(&refusing_cdn(503, Some("2")).await));
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(
        matches!(
            err.downcast_ref::<ForgeError>(),
            Some(ForgeError::Status { status: 503, .. })
        ),
        "{err:#}"
    );
    assert_empty(scratch.path());
}

/// The URL, on [`CDN`], of a server that answers every request with
/// `status` and `retry_after`.
async fn refusing_cdn(status: u16, retry_after: Option<&'static str>) -> String {
    let app = axum::Router::new().fallback(move || async move {
        let mut headers = HeaderMap::new();
        if let Some(value) = retry_after {
            headers.insert("retry-after", HeaderValue::from_static(value));
        }
        (StatusCode::from_u16(status).unwrap(), headers)
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{CDN}:{port}/asset")
}

#[tokio::test]
async fn every_hop_is_resolved_and_dialled_on_the_checked_address() {
    let (fake, _, release) = forge_with_release().await;
    let names = Names::new();
    let forge = forge_for(&fake, policy(&names, &["127.0.0.1/32"]));
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    let scratch = tempfile::tempdir().unwrap();
    // Two hops of the fake's own on the CDN name, after the API's redirect:
    // `.invalid` never resolves, so reaching the fake at all means the
    // connection went to the address the policy checked.
    let port = fake.download_base.rsplit_once(':').unwrap().1;
    let location = format!(
        "http://{CDN}:{port}/hop/2/releases/assets/{}?{}",
        uploaded.id,
        fake.signed_query()
    );
    fake.redirect_override(Some(&location));
    let got = forge.download_asset(&uploaded, scratch.path()).await.unwrap();
    assert_eq!(std::fs::read(got.path()).unwrap(), b"hello");
    assert_eq!(names.lookups.load(Ordering::SeqCst), 3);
    let cdn = fake.requests().into_iter().rfind(|r| r.method == "DOWNLOAD").unwrap();
    assert_eq!(cdn.headers["host"], format!("{CDN}:{port}"));
    assert!(!cdn.headers.contains_key("authorization"), "token sent to the CDN");
    assert!(!cdn.headers.contains_key("cookie"));
}

#[tokio::test]
async fn a_name_resolving_inside_the_network_is_refused_before_any_request() {
    let (fake, forge, release) = forge_with_release().await;
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    let names = Names::new();
    let strict = forge_for(&fake, policy(&names, &[]));
    let scratch = tempfile::tempdir().unwrap();
    fake.redirect_override(Some(&format!("https://{CDN}/a?X-Amz-Signature=s")));
    for (ips, class) in [
        (&["127.0.0.1"][..], "loopback"),
        (&["::1"], "loopback"),
        (&["0.0.0.0"], "unspecified"),
        (&["10.0.0.7"], "private"),
        (&["172.16.0.1"], "private"),
        (&["192.168.1.1"], "private"),
        (&["fd00::1"], "private"),
        (&["100.64.0.1"], "CGNAT"),
        (&["169.254.10.1"], "link-local"),
        (&["fe80::1"], "link-local"),
        (&["169.254.169.254"], "metadata"),
        (&["224.0.0.1"], "multicast"),
        (&["ff02::1"], "multicast"),
        (&["192.0.2.1"], "documentation"),
        (&["2001:db8::1"], "documentation"),
        (&["198.18.0.1"], "benchmarking"),
        (&["::ffff:127.0.0.1"], "loopback"),
        (&["::ffff:10.0.0.1"], "private"),
        (&["::ffff:169.254.169.254"], "metadata"),
        (&["::10.0.0.1"], "private"),
        (&["64:ff9b::a00:1"], "private"),
        // One forbidden address among public ones: the client may pick it.
        (&["1.1.1.1", "10.0.0.1"], "private"),
    ] {
        names.set(ips);
        let before = fake.requests().len();
        let err = strict.download_asset(&uploaded, scratch.path()).await.unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains(class) && text.contains("refused"), "{ips:?}: {text}");
        for ip in ips {
            assert!(!text.contains(ip), "{ips:?}: resolved address in the message: {text}");
        }
        assert_no_secrets(&fake, &err);
        assert_eq!(fake.requests().len(), before + 1, "{ips:?}: followed");
        assert_empty(scratch.path());
    }
}

#[tokio::test]
async fn a_vouched_network_relaxes_nothing_outside_it() {
    let (fake, forge, release) = forge_with_release().await;
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    let names = Names::new();
    let scratch = tempfile::tempdir().unwrap();
    let vouched = forge_for(&fake, policy(&names, &["127.0.0.1/32", "169.254.0.0/16"]));
    for (ips, location, why) in [
        // Outside the vouched range, plain http is still refused...
        (&["10.0.0.7"][..], cdn_url(&fake, "http", CDN, uploaded.id), "not https"),
        // ...and so is the address itself on https.
        (&["10.0.0.7"], format!("https://{CDN}/a"), "forbidden address: private"),
        // A range around the metadata address does not open it.
        (
            &["169.254.169.254"],
            format!("https://{CDN}/a"),
            "forbidden address: cloud metadata",
        ),
        (
            &["127.0.0.1", "10.0.0.7"],
            format!("https://{CDN}/a"),
            "forbidden address: private",
        ),
        (
            &["127.0.0.1"],
            cdn_url(&fake, "http", "unknown.fake.invalid", uploaded.id),
            "could not be resolved",
        ),
    ] {
        names.set(ips);
        fake.redirect_override(Some(&location));
        let before = fake.requests().len();
        let err = vouched.download_asset(&uploaded, scratch.path()).await.unwrap_err();
        assert!(format!("{err:#}").contains(why), "{location} -> {ips:?}: {err:#}");
        assert_no_secrets(&fake, &err);
        assert_eq!(fake.requests().len(), before + 1, "{location}: followed");
    }
    assert_empty(scratch.path());
}

#[tokio::test]
async fn downloads_that_break_size_or_digest_leave_nothing_behind() {
    let (fake, forge, release) = forge_with_release().await;
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    let scratch = tempfile::tempdir().unwrap();

    fake.download_override(Some(b"hello, and then some more"));
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    let longer = format!("{err:#} {err:?}");
    assert!(
        matches!(asset_error(&err), AssetError::SizeMismatch { expected: 5 }),
        "{err:#}"
    );
    assert_empty(scratch.path());

    fake.download_override(Some(b"hell"));
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(
        matches!(asset_error(&err), AssetError::SizeMismatch { expected: 5 }),
        "{err:#}"
    );
    // One text for both, or the forge could find the length of a body it
    // redirected us to by listing a different size on each sync.
    assert_eq!(format!("{err:#} {err:?}"), longer);
    assert_empty(scratch.path());

    fake.download_override(Some(b"jello"));
    let err = forge.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    match asset_error(&err) {
        AssetError::DigestMismatch { asset_id, expected } => {
            assert_eq!(*asset_id, uploaded.id);
            assert_eq!(expected, &sha256_hex(b"hello"));
        }
        other => panic!("expected a digest mismatch, got {other:?}"),
    }
    let text = format!("{err:#} {err:?}");
    assert!(
        !text.contains(&sha256_hex(b"jello")),
        "the body's digest leaked: {text}"
    );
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
        AssetError::DigestMismatch { asset_id, expected } => {
            assert_eq!(*asset_id, fake.assets()[0].id);
            assert_ne!(expected, &sha256_hex(b"hello"));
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
        matches!(asset_error(&short), AssetError::SizeMismatch { expected: 5 }),
        "{short:#}"
    );
    let long = forge
        .upload_asset(release, "long.bin", Box::new(Cursor::new(b"abcdefgh".to_vec())), 5)
        .await
        .unwrap_err();
    assert!(
        matches!(asset_error(&long), AssetError::SizeMismatch { expected: 5 }),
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

/// GitHub answers a taken name with the same 422 as a locked release. Only
/// the second is lasting, so a name that says "immutable" must not pass for it.
#[tokio::test]
async fn a_name_already_taken_is_an_error_that_keeps_the_first_asset() {
    let (fake, forge, release) = forge_with_release().await;
    let name = "immutable-notes.txt";
    let first = upload(&forge, release, name, b"first").await.unwrap();

    let err = upload(&forge, release, name, b"second").await.unwrap_err();

    let refusal = format!("{err:#}");
    assert!(
        refusal.contains("422") && refusal.contains("already_exists"),
        "{refusal}"
    );
    assert!(err.downcast_ref::<AssetError>().is_none(), "{err:#}");
    assert_no_secrets(&fake, &err);
    let kept = fake.assets();
    assert_eq!(kept.len(), 1);
    assert_eq!((kept[0].id, kept[0].body.as_slice()), (first.id, b"first".as_slice()));
}

/// Zeroes without end in sight, counting what was read of them.
struct Endless(Arc<AtomicU64>);

impl AsyncRead for Endless {
    fn poll_read(self: Pin<&mut Self>, _: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let given = buf.initialize_unfilled().len();
        buf.advance(given);
        self.0.fetch_add(given as u64, Ordering::SeqCst);
        Poll::Ready(Ok(()))
    }
}

/// The server never reads the body, so an upload that streams stops at what
/// the sockets buffer, and one that holds the asset in memory reads it whole.
#[tokio::test]
async fn an_upload_reads_its_source_no_faster_than_the_forge_takes_it() {
    const SIZE: u64 = 1 << 30;
    const BUFFERED: u64 = 128 << 20;
    let app = axum::Router::new().fallback(|body: axum::body::Body| async move {
        let _unread = body;
        std::future::pending::<axum::http::StatusCode>().await
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/acme/demo", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let forge = GitHubForge::with_pacing(&url, "tok", quick_pacing()).unwrap();
    let read = Arc::new(AtomicU64::new(0));
    let source = Endless(Arc::clone(&read));
    let sending = tokio::spawn(async move { forge.upload_asset(1, "big.bin", Box::new(source), SIZE).await });

    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut before = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = read.load(Ordering::SeqCst);
        if now > 0 && now == before {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the source never settled: {now}");
        before = now;
    }
    assert!(!sending.is_finished());
    assert!(before < BUFFERED, "{before} bytes read ahead of the forge");
    sending.abort();
}

#[tokio::test]
async fn deleting_an_asset_reports_gone_and_immutable() {
    let (fake, forge, release) = forge_with_release().await;
    let uploaded = upload(&forge, release, "a.bin", b"hello").await.unwrap();
    fake.immutable(true);
    assert_eq!(forge.delete_asset(uploaded.id).await.unwrap(), DeleteOutcome::Immutable);
    let err = upload(&forge, release, "b.bin", b"hello").await.unwrap_err();
    assert!(matches!(asset_error(&err), AssetError::Immutable), "{err:#}");
    fake.immutable(false);
    assert_eq!(forge.delete_asset(uploaded.id).await.unwrap(), DeleteOutcome::Deleted);
    assert_eq!(forge.delete_asset(uploaded.id).await.unwrap(), DeleteOutcome::Gone);
    assert!(fake.assets().is_empty());
}

#[tokio::test]
async fn an_operator_listed_range_admits_the_private_cdn_the_default_refuses() {
    let fake = FakeGitHub::start("acme", "demo").await;
    let tree = git(&fake.git_dir, &["mktree"]).await;
    let commit = git(&fake.git_dir, &["commit-tree", &tree, "-m", "init"]).await;
    git(&fake.git_dir, &["tag", "v1", &commit]).await;
    let open = forge_for(&fake, policy(&Names::new(), &["127.0.0.0/8"]));
    let release = open.create_release("v1", &ReleaseFields::default()).await.unwrap();
    let uploaded = upload(&open, release.id, "a.bin", b"hello").await.unwrap();
    let scratch = tempfile::tempdir().unwrap();

    let got = open.download_asset(&uploaded, scratch.path()).await.unwrap();
    assert_eq!(std::fs::read(got.path()).unwrap(), b"hello");

    let default = GitHubForge::with_pacing(&fake.repo_url("acme", "demo"), &fake.token, quick_pacing()).unwrap();
    let err = default.download_asset(&uploaded, scratch.path()).await.unwrap_err();
    assert!(err.to_string().contains("not https"), "{err:#}");
}

#[tokio::test]
async fn an_upload_in_progress_does_not_hold_up_another_client_of_the_token() {
    let (fake, forge, release) = forge_with_release().await;
    let other = GitHubForge::new(&fake.repo_url("acme", "demo"), &fake.token).unwrap();
    // Never fed, so the upload stays in the middle of its body.
    let (_feed, source) = tokio::io::duplex(8);
    let upload = forge.upload_asset(release, "slow.bin", Box::new(source), 5);

    tokio::select! {
        _ = upload => panic!("the upload has no body to finish with"),
        answer = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            tokio::time::timeout(Duration::from_secs(10), other.get_merge_request(7)).await
        } => assert!(answer.expect("the read waited for the upload").is_ok()),
    }
}
