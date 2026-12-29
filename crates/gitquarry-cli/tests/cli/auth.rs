use crate::server::Server;

#[tokio::test(flavor = "multi_thread")]
async fn login_status_logout_round_trip_through_a_private_hosts_file() {
    let server = Server::start().await;
    let host = [("GQ_HOST", server.url.as_str())];

    let login = server
        .gq_with(
            &["auth", "login", "--with-token", "--json"],
            &host,
            Some(format!("{}\n", server.token).as_bytes()),
        )
        .await;
    login.ok();
    assert_eq!(login.json()["user"], "alice");
    assert_eq!(login.json()["token_store"], "file");

    let file = server.config_dir().join("hosts.toml");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&server.config_dir()), 0o700);
    }

    // No GQ_HOST, no GQ_TOKEN: both come from the file now.
    let status = server.gq_with(&["auth", "status", "--json"], &[], None).await;
    status.ok();
    let body = status.json();
    assert_eq!(body["host"], server.url);
    assert_eq!(body["token_source"], "file");
    assert_eq!(body["whoami"]["user"]["username"], "alice");

    let human = server.gq_with(&["auth", "status"], &[], None).await;
    human.ok();
    assert!(human.stdout.contains("alice"), "{}", human.stdout);

    let logout = server.gq_with(&["auth", "logout", "--json"], &[], None).await;
    logout.ok();
    assert_eq!(logout.json()["logged_out"], true);

    let after = server.gq_with(&["auth", "status", "--json"], &host, None).await;
    after.exits(3);
    assert_eq!(after.json()["error"]["code"], "not_logged_in");
}

#[tokio::test(flavor = "multi_thread")]
async fn login_checks_the_token_before_storing_it() {
    let server = Server::start().await;
    let run = server
        .gq_with(
            &["auth", "login", "--with-token"],
            &[("GQ_HOST", &server.url)],
            Some(b"gqp_not-a-real-token\n"),
        )
        .await;
    run.exits(3);
    assert!(!server.config_dir().join("hosts.toml").exists());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_hosts_file_others_can_read_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start().await;
    server
        .gq_with(
            &["auth", "login", "--with-token"],
            &[("GQ_HOST", &server.url)],
            Some(server.token.as_bytes()),
        )
        .await
        .ok();
    let file = server.config_dir().join("hosts.toml");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

    let run = server.gq_with(&["auth", "status", "--json"], &[], None).await;
    run.exits(1);
    assert_eq!(run.json()["error"]["code"], "config");
    assert!(run.stderr.contains("chmod 600"), "{}", run.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_to_another_origin_is_not_followed_with_the_token() {
    let server = Server::start().await;
    let target = format!("{}/_api/v1/whoami", server.url);
    let app = axum::Router::new().fallback(move || async move { axum::response::Redirect::temporary(&target) });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let elsewhere = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // The target would accept the token, so success means it was sent there.
    let env = [("GQ_HOST", elsewhere.as_str()), ("GQ_TOKEN", server.token.as_str())];
    let run = server.gq_with(&["auth", "status", "--json"], &env, None).await;
    assert_ne!(run.code, 0, "{}", run.stdout);
}

/// The parser quotes the line it stops at, which here is a token's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_hosts_file_is_reported_without_its_tokens() {
    let server = Server::start().await;
    server
        .gq_with(
            &["auth", "login", "--with-token"],
            &[("GQ_HOST", &server.url)],
            Some(server.token.as_bytes()),
        )
        .await
        .ok();
    let file = server.config_dir().join("hosts.toml");
    for (token, line) in [("\"hunter2-marker", "line 2"), ("8675309", "line 2")] {
        // Overwritten in place, so it keeps the private mode `gq` gave it.
        std::fs::write(&file, format!("[hosts.\"https://git.example\"]\ntoken = {token}\n")).unwrap();

        let run = server.gq_with(&["auth", "status", "--json"], &[], None).await;
        run.exits(1);
        assert_eq!(run.json()["error"]["code"], "config");
        assert!(!run.stderr.contains(token.trim_matches('"')), "{}", run.stderr);
        assert!(run.stderr.contains(line), "{}", run.stderr);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hosts_file_from_before_the_keyring_still_works() {
    let server = Server::start().await;
    write_hosts(&server, &format!("token = \"{}\"\nuser = \"alice\"\n", server.token));

    let status = server.gq_with(&["auth", "status", "--json"], &[], None).await;
    status.ok();
    assert_eq!(status.json()["token_source"], "file");
    server.gq_with(&["auth", "logout"], &[], None).await.ok();
}

/// Only on Linux, where [`crate::server::run_gq`] leaves no keyring to reach:
/// on macOS and Windows these would write to the developer's own.
#[cfg(target_os = "linux")]
mod without_a_keyring {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn login_falls_back_to_the_file_and_says_so() {
        let server = Server::start().await;
        let env = [("GQ_HOST", server.url.as_str()), ("GQ_TOKEN_STORE", "auto")];
        let token = Some(server.token.as_bytes());

        let human = server.gq_with(&["auth", "login", "--with-token"], &env, token).await;
        human.ok();
        assert!(human.stdout.contains("hosts.toml"), "{}", human.stdout);
        assert!(human.stderr.contains("plain text"), "{}", human.stderr);

        let json = server
            .gq_with(&["auth", "login", "--with-token", "--json"], &env, token)
            .await;
        json.ok();
        assert_eq!(json.json()["token_store"], "file");
        assert!(json.json()["note"].as_str().unwrap().contains("plain text"));

        server.gq_with(&["auth", "status"], &[], None).await.ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn asking_for_the_keyring_fails_and_stores_nothing() {
        let server = Server::start().await;
        let run = server
            .gq_with(
                &["auth", "login", "--with-token", "--token-store", "keyring", "--json"],
                &[("GQ_HOST", &server.url)],
                Some(server.token.as_bytes()),
            )
            .await;
        run.exits(1);
        assert_eq!(run.json()["error"]["code"], "config");
        assert!(!server.config_dir().join("hosts.toml").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_entry_kept_in_an_unreachable_keyring_is_reported_and_recoverable() {
        let server = Server::start().await;
        write_hosts(&server, "store = \"keyring\"\nuser = \"alice\"\n");

        let status = server.gq_with(&["auth", "status", "--json"], &[], None).await;
        status.exits(1);
        assert_eq!(status.json()["error"]["code"], "config");
        assert!(status.stderr.contains("keyring"), "{}", status.stderr);
        server.gq(&["auth", "status"]).await.ok();

        // The entry has to survive, or the token would stay behind unseen.
        server.gq_with(&["auth", "logout"], &[], None).await.exits(1);
        let hosts = std::fs::read_to_string(server.config_dir().join("hosts.toml")).unwrap();
        assert!(hosts.contains("keyring"), "{hosts}");

        let login = server
            .gq_with(
                &["auth", "login", "--with-token"],
                &[("GQ_HOST", &server.url)],
                Some(server.token.as_bytes()),
            )
            .await;
        login.ok();
        assert!(login.stderr.contains("previous token"), "{}", login.stderr);
        server.gq_with(&["auth", "status"], &[], None).await.ok();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_with_a_token_that_says_keyring_is_refused_without_printing_it() {
    let server = Server::start().await;
    write_hosts(&server, "store = \"keyring\"\ntoken = \"hunter2-marker\"\n");

    let run = server.gq_with(&["auth", "status", "--json"], &[], None).await;
    run.exits(1);
    assert_eq!(run.json()["error"]["code"], "config");
    assert!(!run.stderr.contains("hunter2-marker"), "{}", run.stderr);
}

/// A private hosts file whose only and default entry, this server's, is `entry`.
fn write_hosts(server: &Server, entry: &str) {
    let dir = server.config_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("hosts.toml");
    std::fs::write(
        &file,
        format!("default = \"{0}\"\n\n[hosts.\"{0}\"]\n{entry}", server.url),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}
