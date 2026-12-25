use gitquarry_core::git::{list_refs, update_ref};
use gitquarry_mirror_external::git_remote::*;
use gitquarry_test_support::{Flood, Work, flooding_remote, git, work_remote};
use std::path::Path;

fn capture_git(git_dir: &Path, args: &[&str], stdin: &str) -> String {
    use std::io::Write;
    let mut child = std::process::Command::new("git")
        .env("GIT_DIR", git_dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// One commit whose tree is exactly `files` (name -> content).
fn commit_with_files(git_dir: &Path, parent: Option<&str>, files: &[(&str, &str)], message: &str) -> String {
    let mut tree_input = String::new();
    for (name, content) in files {
        let blob = capture_git(git_dir, &["hash-object", "-w", "--stdin"], content);
        tree_input.push_str(&format!("100644 blob {blob}\t{name}\n"));
    }
    let tree = capture_git(git_dir, &["mktree"], &tree_input);
    let mut args = vec!["commit-tree", tree.as_str()];
    if let Some(p) = parent {
        args.push("-p");
        args.push(p);
    }
    args.push("-m");
    args.push(message);
    capture_git(git_dir, &args, "")
}

#[tokio::test]
async fn ls_remote_refs_lists_every_ref_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let sha = commit_with_files(&git_dir, None, &[("f.txt", "hello\n")], "init");
    update_ref(&git_dir, "refs/heads/main", &sha).await.unwrap();

    let refs = ls_remote_refs(&git_dir.to_string_lossy(), "").await.unwrap();
    assert_eq!(refs.get("refs/heads/main"), Some(&sha));
}

#[tokio::test]
async fn the_remotes_default_branch_is_the_one_its_head_names() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let sha = commit_with_files(&git_dir, None, &[("f.txt", "hello\n")], "init");
    for name in ["refs/heads/main", "refs/heads/trunk", "refs/heads/HEAD"] {
        update_ref(&git_dir, name, &sha).await.unwrap();
    }
    let url = git_dir.to_string_lossy();

    git(&git_dir, &["symbolic-ref", "HEAD", "refs/heads/trunk"]).await;
    let named = remote_default_branch(&url, "").await.unwrap();
    assert_eq!(named.as_deref(), Some("refs/heads/trunk"));

    git(&git_dir, &["symbolic-ref", "HEAD", "refs/heads/unborn"]).await;
    assert_eq!(remote_default_branch(&url, "").await.unwrap(), None);

    git(&git_dir, &["update-ref", "--no-deref", "HEAD", &sha]).await;
    assert_eq!(remote_default_branch(&url, "").await.unwrap(), None);
}

#[tokio::test]
async fn list_refs_with_sha_maps_every_ref_to_its_object() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let sha = commit_with_files(&git_dir, None, &[("f.txt", "hello\n")], "init");
    update_ref(&git_dir, "refs/heads/main", &sha).await.unwrap();
    update_ref(&git_dir, "refs/tags/v1", &sha).await.unwrap();

    let refs = list_refs_with_sha(&git_dir).await.unwrap();
    assert_eq!(refs.get("refs/heads/main"), Some(&sha));
    assert_eq!(refs.get("refs/tags/v1"), Some(&sha));
}

#[test]
fn redact_url_strips_embedded_credentials() {
    let text = "fatal: could not push to https://x-access-token:ghp_secret@github.com/a/b.git";
    let redacted = redact_url(text);
    assert!(!redacted.contains("ghp_secret"));
    assert!(redacted.contains("https://github.com/a/b.git"));
}

#[test]
fn redact_url_strips_every_occurrence() {
    let text = "https://tok:s3cr3t@host/a first, https://tok:s3cr3t@host/a again";
    let redacted = redact_url(text);
    assert!(!redacted.contains("s3cr3t"));
}

#[tokio::test]
async fn ls_remote_refs_skips_the_peeled_entry_of_an_annotated_tag() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("repo.git");
    std::fs::create_dir_all(&git_dir).unwrap();
    git(&git_dir, &["init", "--quiet", "--bare"]).await;
    let sha = commit_with_files(&git_dir, None, &[("f.txt", "hello\n")], "init");
    update_ref(&git_dir, "refs/heads/main", &sha).await.unwrap();
    git(&git_dir, &["tag", "-a", "v1", "-m", "release", &sha]).await;

    let refs = ls_remote_refs(&git_dir.to_string_lossy(), "").await.unwrap();
    // The tag itself is a real ref (pointing at the tag object, not the
    // commit); its `^{}` companion is not a name any refspec can carry.
    assert!(refs.contains_key("refs/tags/v1"));
    assert_ne!(refs.get("refs/tags/v1"), Some(&sha));
    assert!(
        refs.keys().all(|name| !name.ends_with("^{}")),
        "peeled entries leaked into the ref map: {:?}",
        refs.keys().collect::<Vec<_>>()
    );
}

/// An untrusted fetch may use only the transport its URL names: a local path
/// reads a local repo, but a `file://` URL (a transport git allows by
/// default) or any other scheme gets none.
#[tokio::test]
async fn an_untrusted_fetch_uses_only_the_transport_its_url_names() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.git");
    git(dir.path(), &["init", "-q", "--bare", "source.git"]).await;
    let commit = commit_with_files(&source, None, &[("f.txt", "x\n")], "one");
    update_ref(&source, "refs/heads/main", &commit).await.unwrap();
    let refspecs = ["+refs/heads/main:refs/heads/fetched".to_string()];

    for (url, allowed) in [
        (source.to_string_lossy().to_string(), true),
        (format!("file://{}", source.display()), false),
        (format!("ext::git --git-dir {} %s", source.display()), false),
    ] {
        let quarantine = dir.path().join(format!("q-{allowed}-{}", url.len()));
        git(dir.path(), &["init", "-q", "--bare", &quarantine.to_string_lossy()]).await;
        let fetched = fetch_untrusted(&quarantine, &url, "t", &refspecs, 10 << 20, None).await;
        assert_eq!(fetched.is_ok(), allowed, "{url}: {fetched:?}");
        assert_eq!(
            list_refs(&quarantine)
                .await
                .unwrap()
                .contains(&"refs/heads/fetched".to_string()),
            allowed
        );
    }
}

/// Over what is read of git's output, and over what git itself can hold.
#[tokio::test]
async fn a_forge_that_floods_its_refs_is_given_up_on() {
    for (flood, why) in [
        (Flood::Refs(1_200_000), "67108864 bytes"),
        (Flood::EndlessRefs, "1073741824 bytes of memory"),
    ] {
        let url = format!("{}/acme/demo", flooding_remote(flood).await);
        let err = ls_remote_refs(&url, "t").await.unwrap_err();
        assert!(format!("{err:#}").contains(why), "{flood:?}: {err:#}");
    }
}

#[tokio::test]
async fn a_forge_that_floods_a_fetch_with_messages_is_given_up_on() {
    let url = format!("{}/acme/demo", flooding_remote(Flood::EndlessMessages).await);
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "--bare"]).await;

    let refspecs = ["+refs/heads/a:refs/heads/fetched".to_string()];
    let err = fetch_untrusted(dir.path(), &url, "t", &refspecs, 10 << 20, None)
        .await
        .unwrap_err();

    assert!(format!("{err:#}").contains("268435456 bytes"), "{err:#}");
}

/// Processes that still run with `url` among their arguments.
fn running_against(url: &str) -> Vec<String> {
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|process| std::fs::read(process.path().join("cmdline")).ok())
        .map(|command| String::from_utf8_lossy(&command).replace('\0', " "))
        .filter(|command| command.contains(url))
        .collect()
}

/// `git ls-remote` came first and saw nothing wrong: a forge can answer each
/// request differently.
#[tokio::test]
async fn a_forge_that_floods_a_fetch_or_a_push_with_refs_is_given_up_on() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "--bare"]).await;
    let sha = commit_with_files(dir.path(), None, &[("f.txt", "hello\n")], "init");
    update_ref(dir.path(), "refs/heads/main", &sha).await.unwrap();
    let main = ["refs/heads/main:refs/heads/main".to_string()];
    let url = format!("{}/acme/demo", flooding_remote(Flood::EndlessRefs).await);
    let fetched = fetch_untrusted(dir.path(), &url, "t", &main, 10 << 20, None).await;
    let pushed = push_to_remote_url(dir.path(), &url, "t", &main, None).await;

    for (run, outcome) in [("fetch", fetched.map(|_| ())), ("push", pushed)] {
        // Not the message of the timeout, which also ends the run, in the end.
        let err = outcome.unwrap_err();
        assert!(
            format!("{err:#}").contains("1073741824 bytes of memory"),
            "{run}: {err:#}"
        );
    }
    // What holds the refs is not git itself but its helper, which nothing else
    // would end while the forge keeps sending.
    for _ in 0..50 {
        if running_against(&url).is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("still running: {:?}", running_against(&url));
}

/// A pack under 1 MiB that needs 128 MiB of memory, over and over, so that one
/// look of the watch in between isn't what decides. With more objects than git
/// unpacks one by one, so that `index-pack` takes it.
async fn small_pack_of_huge_blobs() -> Work {
    let work = Work::new().await;
    let names: Vec<String> = (0..120).map(|n| format!("f{n}")).collect();
    let big: Vec<(String, String)> = (0..6)
        .map(|n| (format!("big{n}"), n.to_string().repeat(128 << 20)))
        .collect();
    let small = names.iter().map(|name| (name.as_str(), name.as_str()));
    let files: Vec<(&str, &str)> = small
        .chain(big.iter().map(|(name, text)| (name.as_str(), text.as_str())))
        .collect();
    work.commit(&files, "big").await;
    work
}

#[tokio::test]
async fn a_pack_that_takes_more_memory_than_the_operator_allows_is_given_up_on() {
    let work = small_pack_of_huge_blobs().await;
    let url = format!("{}/acme/demo", work_remote(&work).await);
    let main = ["refs/heads/main:refs/heads/main".to_string()];
    let fetch = async |limit| {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--bare"]).await;
        fetch_untrusted(dir.path(), &url, "t", &main, 10 << 20, limit).await
    };

    let err = fetch(Some(64 << 20)).await.unwrap_err();
    assert!(format!("{err:#}").contains("67108864 bytes"), "{err:#}");
    assert!(format!("{err:#}").contains("pack_max_memory_mib"), "{err:#}");
    assert_eq!(fetch(Some(1 << 30)).await.unwrap(), Fetched::Done);
    assert_eq!(fetch(None).await.unwrap(), Fetched::Done);

    let public = tempfile::tempdir().unwrap();
    git(public.path(), &["init", "-q", "--bare"]).await;
    let to = public.path().to_string_lossy();
    let head = ["HEAD:refs/heads/main".to_string()];
    let err = push_to_remote_url(&work.git_dir(), &to, "t", &head, Some(64 << 20))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("pack_max_memory_mib"), "{err:#}");
    push_to_remote_url(&work.git_dir(), &to, "t", &head, None)
        .await
        .unwrap();
}

/// Set to the directory the test below prepared, in the process it starts.
const POISONED_DIR: &str = "GITQUARRY_TEST_POISONED_DIR";

/// This test binary is run again as an account whose git config, and the one of
/// the checkout it is started in, send the forge's URL somewhere else: the
/// server would talk to an address nobody checked against its allowed hosts.
#[tokio::test]
async fn the_servers_git_config_does_not_reach_the_forge() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let config = format!(
        "[url \"{root}/elsewhere/\"]\n\tinsteadOf = {root}/forge/\n",
        root = root.display()
    );
    for repo in ["forge/demo.git", "local.git"] {
        git(root, &["init", "-q", "--bare", repo]).await;
        let bare = root.join(repo);
        let sha = commit_with_files(&bare, None, &[("f.txt", repo)], "one");
        update_ref(&bare, "refs/heads/main", &sha).await.unwrap();
    }
    std::fs::create_dir(root.join("home")).unwrap();
    std::fs::write(root.join("home/.gitconfig"), &config).unwrap();
    git(root, &["init", "-q", "checkout"]).await;
    std::fs::write(root.join("checkout/.git/config"), &config).unwrap();

    for home in ["home", "checkout"] {
        let out = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                "--nocapture",
                "git_remote::forge_calls_with_a_poisoned_config",
            ])
            .current_dir(root.join("checkout"))
            .env(POISONED_DIR, root)
            .env("HOME", root.join(home))
            .output()
            .await
            .unwrap();
        let report = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "HOME={home}: {report}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(report.contains("1 passed"), "the child test didn't run: {report}");
    }
}

#[tokio::test]
#[ignore = "run by the_servers_git_config_does_not_reach_the_forge, in the environment it sets"]
async fn forge_calls_with_a_poisoned_config() {
    let Some(root) = std::env::var_os(POISONED_DIR) else {
        return;
    };
    let root = Path::new(&root);
    let forge = root.join("forge/demo.git").to_string_lossy().to_string();
    let local = root.join("local.git");

    let listed = ls_remote_refs(&forge, "t").await.map(|refs| refs.len());
    let pushed = push_to_remote_url(
        &local,
        &forge,
        "t",
        &["refs/heads/main:refs/heads/pushed".to_string()],
        None,
    )
    .await;
    let fetched = fetch_tip_from_remote_url(&local, &forge, "t", "refs/heads/main", None).await;

    assert!(
        listed.is_ok() && pushed.is_ok() && fetched.is_ok(),
        "ls-remote: {listed:?}\npush: {pushed:?}\nfetch: {fetched:?}"
    );
}
