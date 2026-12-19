use crate::server::{REPO, Server};
use std::time::Duration;

/// Bytes no text decoding would leave alone: every byte value, NULs
/// included, in an order that isn't a simple repetition.
fn payload() -> Vec<u8> {
    let mut state = 0x2545_f491_u32;
    (0..300_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()[0]
        })
        .collect()
}

/// The source archives a create starts in the background change the
/// release's assets; wait for them before touching assets.
async fn wait_for_archives(server: &Server, tag: &str) {
    for _ in 0..120 {
        let view = server.gq(&["release", "view", "-R", REPO, tag, "--json"]).await;
        if view.ok().json()["assets"].as_array().unwrap().len() == 2 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("the source archives never showed up");
}

#[tokio::test(flavor = "multi_thread")]
async fn release_with_an_asset_round_trip() {
    let server = Server::start().await;

    let dry = server
        .gq(&[
            "release",
            "create",
            "-R",
            REPO,
            "v1.0",
            "--target",
            "main",
            "--dry-run",
            "--json",
        ])
        .await;
    dry.ok();
    assert_eq!(dry.json()["tag_created"], true);
    let missing = server.gq(&["release", "view", "-R", REPO, "v1.0", "--json"]).await;
    missing.exits(4);

    let created = server
        .gq(&[
            "release", "create", "-R", REPO, "v1.0", "--target", "main", "--title", "First", "--notes", "Hello",
            "--json",
        ])
        .await;
    created.ok();
    assert_eq!(created.json()["tag"], "v1.0");
    assert_eq!(created.json()["tag_created"], true);
    wait_for_archives(&server, "v1.0").await;

    let file = server.home.path().join("tool.bin");
    let bytes = payload();
    std::fs::write(&file, &bytes).unwrap();
    let dry = server
        .gq(&[
            "release",
            "asset",
            "upload",
            "-R",
            REPO,
            "v1.0",
            file.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .await;
    dry.ok();
    assert_eq!(dry.json()["name"], "tool.bin");
    assert_eq!(dry.json()["size"], bytes.len());
    let view = server.gq(&["release", "view", "-R", REPO, "v1.0", "--json"]).await;
    assert_eq!(view.ok().json()["assets"].as_array().unwrap().len(), 2);

    let uploaded = server
        .gq(&[
            "release",
            "asset",
            "upload",
            "-R",
            REPO,
            "v1.0",
            file.to_str().unwrap(),
            "--json",
        ])
        .await;
    uploaded.ok();
    assert_eq!(uploaded.json()["name"], "tool.bin");
    assert_eq!(uploaded.json()["size"], bytes.len());

    let to_file = server
        .gq(&[
            "release", "asset", "download", "-R", REPO, "v1.0", "tool.bin", "-o", "copy.bin", "--json",
        ])
        .await;
    to_file.ok();
    assert_eq!(to_file.json()["bytes"], bytes.len());
    assert!(std::fs::read(server.home.path().join("copy.bin")).unwrap() == bytes);
    let exists = server
        .gq(&[
            "release", "asset", "download", "-R", REPO, "v1.0", "tool.bin", "-o", "copy.bin",
        ])
        .await;
    exists.exits(2);

    let to_stdout = tokio::process::Command::new(env!("CARGO_BIN_EXE_gq"))
        .args([
            "release", "asset", "download", "-R", REPO, "v1.0", "tool.bin", "-o", "-",
        ])
        .env_clear()
        .env("HOME", server.home.path())
        .env("GQ_HOST", &server.url)
        .env("GQ_TOKEN", &server.token)
        .output()
        .await
        .unwrap();
    assert!(to_stdout.status.success());
    assert!(to_stdout.stdout == bytes, "stdout differs from the uploaded bytes");

    let refused = server
        .gq(&["release", "asset", "delete", "-R", REPO, "v1.0", "tool.bin"])
        .await;
    refused.exits(2);
    server
        .gq(&[
            "release", "asset", "delete", "-R", REPO, "v1.0", "tool.bin", "--yes", "--json",
        ])
        .await
        .ok();
    let gone = server
        .gq(&[
            "release",
            "asset",
            "download",
            "-R",
            REPO,
            "v1.0",
            "tool.bin",
            "-o",
            "again.bin",
        ])
        .await;
    gone.exits(4);
    assert!(!server.home.path().join("again.bin").exists());

    let edited = server
        .gq(&["release", "edit", "-R", REPO, "v1.0", "--prerelease", "true", "--json"])
        .await;
    assert_eq!(edited.ok().json()["prerelease"], true);
    let list = server.gq(&["release", "list", "-R", REPO]).await;
    list.ok();
    assert!(
        list.stdout.contains("v1.0") && list.stdout.contains("prerelease"),
        "{}",
        list.stdout
    );

    let delete_refused = server.gq(&["release", "delete", "-R", REPO, "v1.0"]).await;
    delete_refused.exits(2);
    server
        .gq(&["release", "delete", "-R", REPO, "v1.0", "--yes", "--json"])
        .await
        .ok();
    let after = server.gq(&["release", "view", "-R", REPO, "v1.0", "--json"]).await;
    after.exits(4);
    assert_eq!(after.json()["error"]["status"], 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tag_holding_a_slash_reaches_its_release() {
    let server = Server::start().await;
    server
        .gq(&["release", "create", "-R", REPO, "v2/rc1", "--target", "main", "--json"])
        .await
        .ok();
    let view = server.gq(&["release", "view", "-R", REPO, "v2/rc1", "--json"]).await;
    assert_eq!(view.ok().json()["tag"], "v2/rc1");
    assert!(
        view.json()["url"].as_str().unwrap().ends_with("/releases/v2%2Frc1"),
        "{}",
        view.stdout
    );
}
