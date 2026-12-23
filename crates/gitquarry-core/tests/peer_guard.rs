//! What core lets a peer's URL point it at: `peer_guard::check` on its own,
//! and the layer-2 `git fetch` behind `open_remote_mirror_at` against real
//! sockets.

use gitquarry_core::peer_guard::{PeerTransport, check};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A listener that only counts the TCP connections it receives: whatever
/// protocol the client meant to speak, a count above zero means it got here.
async fn counting_listener() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    (addr, hits)
}

/// A peer whose every answer is a redirect to `location`.
async fn redirecting_peer(location: String) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(move || {
        let location = location.clone();
        async move {
            (
                axum::http::StatusCode::FOUND,
                [(axum::http::header::LOCATION, location)],
            )
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn an_internal_peer_address_is_refused_unless_insecure_peers_are_allowed() {
    for url in [
        "https://127.0.0.1:8443/acme/demo",
        "https://[::1]/acme/demo",
        "https://169.254.169.254/latest",
        "https://10.1.2.3/acme/demo",
        "https://[::ffff:192.168.1.1]/acme/demo",
        "ssh://git@127.0.0.1/acme/demo",
        "https://localhost/acme/demo",
    ] {
        let err = check(url, PeerTransport::SecureOnly).await.unwrap_err();
        assert!(err.to_string().contains("allow_insecure_peers"), "{url}: {err:#}");
        check(url, PeerTransport::AllowInsecure).await.unwrap();
    }
}

#[tokio::test]
async fn a_public_peer_address_passes_and_http_needs_the_opt_in() {
    check("https://1.1.1.1/acme/demo", PeerTransport::SecureOnly)
        .await
        .unwrap();
    check("ssh://git@1.1.1.1/acme/demo", PeerTransport::SecureOnly)
        .await
        .unwrap();
    let err = check("http://1.1.1.1/acme/demo", PeerTransport::SecureOnly)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("http://"), "{err:#}");
    check("http://1.1.1.1/acme/demo", PeerTransport::AllowInsecure)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_peer_url_with_another_git_transport_is_refused_even_in_a_lab() {
    for url in ["file:///etc", "ext::sh -c touch% /tmp/pwned", "git://1.1.1.1/acme/demo"] {
        assert!(
            check(url, PeerTransport::AllowInsecure).await.is_err(),
            "{url} was accepted"
        );
    }
}

#[tokio::test]
async fn a_remote_mirror_never_fetches_from_an_internal_peer_by_default() {
    let (addr, hits) = counting_listener().await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());

    for base in [format!("https://{addr}"), format!("http://{addr}")] {
        let Err(err) = ctx.open_remote_mirror_at("instance-b", &base, "acme/demo").await else {
            panic!("{base} was fetched from");
        };
        assert!(err.to_string().contains("allow_insecure_peers"), "{err:#}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "git connected to the internal peer");
    assert!(!ctx.mirrors_root.join("_remote/instance-b/acme/demo").exists());
}

/// A peer that answers with a redirect to somewhere else on the internal
/// network: git must not follow it, not even the first one, which its own
/// default (`http.followRedirects=initial`) would.
#[tokio::test]
async fn a_remote_mirror_fetch_does_not_follow_a_peer_redirect() {
    let (target, hits) = counting_listener().await;
    let peer = redirecting_peer(format!("http://{target}/acme/demo/info/refs?service=git-upload-pack")).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::lab_peers(dir.path());

    assert!(
        ctx.open_remote_mirror_at("instance-b", &peer, "acme/demo")
            .await
            .is_err()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "git followed the redirect");
}

/// git refuses a dash-leading ssh host since 2.17; this doesn't rely on the
/// git on the server being that recent (FED-C-016). A host or user with
/// shell syntax in it is refused too: it ends up in an ssh command line.
#[tokio::test]
async fn an_ssh_host_or_user_that_reads_as_an_option_is_refused_even_in_a_lab() {
    for url in [
        "ssh://-oProxyCommand=touch$IFS/acme/demo",
        "ssh://-oProxyCommand=x@1.1.1.1/acme/demo",
        "ssh://git@one;id.example/acme/demo",
    ] {
        assert!(
            check(url, PeerTransport::AllowInsecure).await.is_err(),
            "{url} was accepted"
        );
        let dir = tempfile::tempdir().unwrap();
        let ctx = gitquarry_test_support::lab_peers(dir.path());
        let base = url.trim_end_matches("/acme/demo");
        assert!(
            ctx.open_remote_mirror_at("instance-b", base, "acme/demo")
                .await
                .is_err()
        );
        assert!(!ctx.mirrors_root.join("_remote/instance-b/acme/demo").exists());
    }
}

/// A password in a peer URL would go to whoever the URL names, and the URL
/// shows up in errors and logs.
#[tokio::test]
async fn a_peer_url_with_credentials_is_refused() {
    for url in [
        "https://user:hunter2@1.1.1.1/acme/demo",
        "https://hunter2@1.1.1.1/acme/demo",
        "ssh://git:hunter2@1.1.1.1/acme/demo",
    ] {
        let err = check(url, PeerTransport::AllowInsecure).await.unwrap_err();
        assert!(!format!("{err:#}").contains("hunter2"), "{err:#}");
    }
}

/// Refused for something else before its credentials are looked at.
#[tokio::test]
async fn a_peer_url_refused_for_another_reason_does_not_show_its_credentials() {
    for url in [
        "http://user:hunter2@1.1.1.1/acme/demo",
        "ftp://user:hunter2@1.1.1.1/acme/demo",
        "https://user:hunter2@1.1.1.1:99999/acme/demo",
        "user:hunter2@1.1.1.1/acme/demo",
    ] {
        let err = check(url, PeerTransport::SecureOnly).await.unwrap_err();
        assert!(!format!("{err:#}").contains("hunter2"), "{url}: {err:#}");
    }
}

/// ssh resolves the host itself, so an `ssh://` peer is reached at the
/// address that was checked, with the name kept for its host key. Needs DNS.
#[tokio::test]
#[ignore = "resolves a public name"]
async fn an_ssh_peer_is_pinned_to_the_checked_address() {
    let checked = check("ssh://git@github.com/acme/demo", PeerTransport::SecureOnly)
        .await
        .unwrap();
    let host = reqwest::Url::parse(checked.url())
        .unwrap()
        .host_str()
        .unwrap()
        .to_string();
    assert!(
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok(),
        "{}",
        checked.url()
    );
    let args: Vec<String> = checked.git_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert!(args.iter().any(|a| a.contains("HostKeyAlias=github.com")), "{args:?}");
}

/// A peer that asks for Basic credentials and keeps every one it is sent,
/// and the count of requests it got.
async fn credential_hungry_peer() -> (String, Arc<std::sync::Mutex<Vec<String>>>, Arc<AtomicUsize>) {
    use axum::http::{HeaderMap, StatusCode, header};
    let (got, hits) = (
        Arc::new(std::sync::Mutex::new(Vec::new())),
        Arc::new(AtomicUsize::new(0)),
    );
    let (seen, counter) = (Arc::clone(&got), Arc::clone(&hits));
    let app = axum::Router::new().fallback(move |headers: HeaderMap| {
        counter.fetch_add(1, Ordering::SeqCst);
        if let Some(value) = headers.get(header::AUTHORIZATION) {
            seen.lock().unwrap().push(value.to_str().unwrap().to_string());
        }
        async {
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Basic realm=\"peer\"")],
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), got, hits)
}

/// The account this server runs as may have git credentials of its own, in
/// a helper or in curl's `.netrc`, and a peer only has to answer 401 to ask
/// for them. The test binary runs itself again with such an account's `HOME`.
#[tokio::test]
async fn a_peer_that_asks_for_credentials_never_gets_the_operators() {
    for (file, contents) in [
        (
            ".gitconfig",
            "[credential]\n\thelper = \"!f() { echo username=op; echo password=hunter2; }; f\"\n",
        ),
        (".netrc", "default login op password hunter2\n"),
        (
            ".gitconfig",
            "[http]\n\textraHeader = \"Authorization: Basic b3A6aHVudGVyMg==\"\n",
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(file), contents).unwrap();
        let out = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture", "view_a_credential_hungry_peer"])
            .env("HOME", home.path())
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .await
            .unwrap();
        let report = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{contents}{report}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(report.contains("1 passed"), "the child test didn't run: {report}");
    }
}

#[tokio::test]
#[ignore = "run by a_peer_that_asks_for_credentials_never_gets_the_operators, in the environment it sets"]
async fn view_a_credential_hungry_peer() {
    let (peer, got, hits) = credential_hungry_peer().await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::lab_peers(dir.path());

    assert!(
        ctx.open_remote_mirror_at("instance-b", &peer, "acme/demo")
            .await
            .is_err()
    );

    assert!(hits.load(Ordering::SeqCst) > 0, "git never reached the peer");
    assert_eq!(*got.lock().unwrap(), Vec::<String>::new());
}
