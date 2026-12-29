//! The commands that make a secret: where it goes is chosen, or nothing is
//! made.

use crate::instance::{Instance, PASSPHRASE};
use gitquarry_core::auth::access;
use gitquarry_core::storage::audit;
use gitquarry_test_support::private_file::write_private;
use std::fs::OpenOptions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const HOOK_URL: &str = "https://198.51.100.7/hook";

/// An instance with the account `root` and the repo `root/proj`.
async fn instance(dir: &Path) -> Instance {
    let instance = Instance::new(dir, "[webhooks]\nallow_cidrs = [\"198.51.100.7/32\"]\n");
    // `gitquarry federation` reads it for every command; nothing listens here.
    write_private(
        dir.join("gitquarry-federation.toml"),
        format!(
            "driver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n\
             instance_name = \"node\"\nlisten = \"127.0.0.1:1\"\n\
             core_internal_url = \"http://127.0.0.1:1/_internal\"\n\
             internal_token = \"0123456789abcdef0123456789abcdef\"\n",
            instance.bucket().to_string_lossy()
        ),
    )
    .unwrap();
    instance.ok(&["init"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    instance.ok(&["repo", "create", "root/proj"], "");
    instance
}

const TOKEN: [&str; 8] = [
    "token",
    "create",
    "--user",
    "root",
    "--label",
    "t",
    "--scope",
    "account:read",
];

const FEDERATION_TOKEN: [&str; 9] = [
    "federation",
    "token",
    "create",
    "--user",
    "root",
    "--label",
    "f",
    "--repo",
    "root/proj",
];

const WEBHOOK: [&str; 7] = ["webhook", "add", "root/proj", "--events", "push", "--url", HOOK_URL];

fn with<'a>(command: &[&'a str], more: &[&'a str]) -> Vec<&'a str> {
    [command, more].concat()
}

/// The lines of a `list` command after its header.
fn rows(instance: &Instance, command: &[&str]) -> usize {
    instance.ok(command, "").lines().count() - 1
}

fn made(instance: &Instance) -> [usize; 3] {
    [
        rows(instance, &["token", "list", "--user", "root"]),
        rows(instance, &["federation", "token", "list", "--user", "root"]),
        rows(instance, &["webhook", "list", "root/proj"]),
    ]
}

fn webhook_id(instance: &Instance) -> String {
    let list = instance.ok(&["webhook", "list", "root/proj"], "");
    list.lines().nth(1).unwrap().split('\t').next().unwrap().to_string()
}

async fn has_totp_secret(instance: &Instance) -> bool {
    let ctx = instance.ctx().await;
    let (user, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "root")
        .await
        .unwrap();
    user.unwrap().totp_secret.is_some()
}

async fn actions(instance: &Instance) -> Vec<String> {
    let ctx = instance.ctx().await;
    let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    entries.into_iter().map(|entry| entry.action).collect()
}

/// Runs with a stdout that takes nothing.
fn onto_a_full_disk(instance: &Instance, args: &[&str]) -> Output {
    let full = OpenOptions::new().write(true).open("/dev/full").unwrap();
    instance
        .command(args)
        .stdin(Stdio::null())
        .stdout(full)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap()
}

/// A `wl-copy` that runs `script`, in a directory to be the whole `PATH`.
/// Written by a shell: a file this process had open for writing can be busy
/// when another test's fork still holds it.
fn fake_wl_copy(dir: &Path, script: &str) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let made = Command::new("/bin/sh")
        .args([
            "-c",
            "printf '#!/bin/sh\\n%s\\n' \"$1\" > \"$2\" && chmod 700 \"$2\"",
            "sh",
            script,
        ])
        .arg(bin.join("wl-copy"))
        .status()
        .unwrap();
    assert!(made.success());
    bin
}

fn with_clipboard(instance: &Instance, path: &Path, args: &[&str]) -> Output {
    instance
        .command(args)
        .env("PATH", path)
        .env("WAYLAND_DISPLAY", "wayland-test")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[tokio::test]
async fn without_out_copy_or_show_nothing_is_made() {
    let dir = tempfile::tempdir().unwrap();
    let instance = instance(dir.path()).await;
    let says_how = |args: &[&str]| {
        let error = instance.refused(args, "");
        for flag in ["--out", "--copy", "--show", "nothing was done"] {
            assert!(error.contains(flag), "{args:?}: {error}");
        }
    };
    // `refused` reads stdout through a pipe: a redirection doesn't stand for
    // `--show`.
    says_how(&TOKEN);
    says_how(&FEDERATION_TOKEN);
    says_how(&WEBHOOK);
    says_how(&["user", "2fa", "start", "root"]);
    says_how(&["user", "2fa", "confirm", "root"]);
    says_how(&["user", "2fa", "recovery-codes", "root"]);
    assert_eq!(made(&instance), [0, 0, 0]);
    assert!(!has_totp_secret(&instance).await);

    instance.ok(&with(&WEBHOOK, &["--show"]), "");
    let id = webhook_id(&instance);
    says_how(&["webhook", "rotate-secret", "root/proj", &id]);
    assert!(!actions(&instance).await.contains(&"webhook.rotate_secret".to_string()));

    let error = instance.refused(&with(&TOKEN, &["--show", "--copy"]), "");
    assert!(error.contains("give one"), "{error}");
    let own = dir.path().join("own");
    std::fs::write(&own, "a-secret-of-the-operators-own-0123\n").unwrap();
    let own = own.to_string_lossy();
    let rotate = ["webhook", "rotate-secret", "root/proj", &id, "--secret-file", &own];
    let error = instance.refused(&with(&rotate, &["--show"]), "");
    assert!(error.contains("--secret-file gives the secret"), "{error}");
}

#[tokio::test]
async fn out_writes_a_private_new_file_and_prints_only_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let instance = instance(dir.path()).await;
    let commands: [(&str, &[&str], &str); 4] = [
        ("token", &TOKEN, "gqpat_"),
        ("federation", &FEDERATION_TOKEN, ""),
        ("webhook", &WEBHOOK, ""),
        ("totp", &["user", "2fa", "start", "root"], "otpauth://"),
    ];
    for (name, command, start) in commands {
        let file = dir.path().join(name);
        let path = file.to_string_lossy().into_owned();
        let out = instance.run(&with(command, &["--out", &path]), "");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name}: {said}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{path}\n"));
        let secret = std::fs::read_to_string(&file).unwrap();
        assert!(secret.starts_with(start) && secret.lines().count() == 1, "{name}");
        assert!(!said.contains(secret.trim()), "{name}: {said}");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(made(&instance), [1, 1, 1]);
}

#[tokio::test]
async fn out_refuses_what_is_already_there_and_a_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let instance = instance(dir.path()).await;
    let taken = dir.path().join("taken");
    std::fs::write(&taken, "mine").unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    for path in [&taken, &link] {
        let path = path.to_string_lossy().into_owned();
        for command in [&TOKEN[..], &FEDERATION_TOKEN, &WEBHOOK] {
            let error = instance.refused(&with(command, &["--out", &path]), "");
            assert!(error.contains("nothing was done"), "{error}");
        }
    }
    assert_eq!(std::fs::read_to_string(&taken).unwrap(), "mine");
    assert!(!target.exists());
    assert_eq!(made(&instance), [0, 0, 0]);

    // A command that fails after the file is made takes it away again.
    let unused = dir.path().join("unused");
    let path = unused.to_string_lossy().into_owned();
    instance.refused(&["token", "create", "--user", "root", "--out", &path], "");
    assert!(!unused.exists());
}

#[tokio::test]
async fn copy_gives_the_secret_to_the_clipboard_on_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let instance = instance(dir.path()).await;
    let clipboard = dir.path().join("clipboard");
    let arguments = dir.path().join("arguments");
    let script = format!(
        "printf '%s' \"$*\" >> '{}'\n/bin/cat > '{}'",
        arguments.display(),
        clipboard.display()
    );
    let bin = fake_wl_copy(dir.path(), &script);

    let out = with_clipboard(&instance, &bin, &with(&TOKEN, &["--copy"]));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "copied\n");
    let secret = std::fs::read_to_string(&clipboard).unwrap();
    assert!(secret.starts_with("gqpat_"));
    assert!(!said.contains(&secret), "{said}");
    assert_eq!(std::fs::read_to_string(&arguments).unwrap(), "");
}

#[tokio::test]
async fn copy_without_a_clipboard_makes_nothing_and_prints_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let instance = instance(dir.path()).await;
    let empty = dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let broken = fake_wl_copy(dir.path(), "exit 1");
    for path in [&empty, &broken] {
        for command in [&TOKEN[..], &FEDERATION_TOKEN, &WEBHOOK] {
            let out = with_clipboard(&instance, path, &with(command, &["--copy"]));
            assert!(!out.status.success());
            assert_eq!(String::from_utf8_lossy(&out.stdout), "");
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(error.contains("no clipboard"), "{error}");
        }
    }
    assert_eq!(made(&instance), [0, 0, 0]);
}

#[tokio::test]
async fn a_secret_that_cannot_be_delivered_is_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let instance = instance(dir.path()).await;
    for command in [&TOKEN[..], &FEDERATION_TOKEN, &WEBHOOK] {
        let out = onto_a_full_disk(&instance, &with(command, &["--show"]));
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && error.contains("as nobody got"), "{error}");
    }
    assert_eq!(made(&instance), [0, 0, 0]);

    // A clipboard that takes the empty trial and then fails.
    let bin = fake_wl_copy(dir.path(), "test -z \"$(/bin/cat)\"");
    let out = with_clipboard(&instance, &bin, &with(&TOKEN, &["--copy"]));
    assert!(!out.status.success());
    assert_eq!(made(&instance), [0, 0, 0]);

    // A rotation keeps the old secret: the new one is delivered first.
    instance.ok(&with(&WEBHOOK, &["--show"]), "");
    let id = webhook_id(&instance);
    let out = onto_a_full_disk(&instance, &["webhook", "rotate-secret", "root/proj", &id, "--show"]);
    assert!(!out.status.success());
    assert!(!actions(&instance).await.contains(&"webhook.rotate_secret".to_string()));
}
