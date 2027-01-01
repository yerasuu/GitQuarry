//! `gitquarry fsck --inherited-data` run as the real binary against a local
//! bucket with copies made as they were before #868, whole: what it finds in a
//! fork and a template copy, how sure it says it is, and what it must not
//! take for inherited. The tracker's data is written through its own storage
//! code, so a key it starts writing elsewhere shows.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::crypto::{CompressionStrategy, bootstrap};
use gitquarry_core::domain::repo;
use gitquarry_core::migrations;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::remote::{ReleaseMeta, TrashCause};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Cas, audit, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::ctx;
use gitquarry_tracker::storage::board::{Board, BoardCard, BoardColumn, CardRef, put_board};
use gitquarry_tracker::storage::issue_time::{self, TimeEntry, TimeKey};
use gitquarry_tracker::storage::issues::{self, IssueComment, IssueMeta};
use gitquarry_tracker::storage::milestones::{MilestoneMeta, put_milestone};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const PASSPHRASE: &str = "hunter2";
/// In every text the check reads, none of which may reach its output.
const SECRET: &str = "secret-marker-876-never-printed";
/// Later than any copy these tests make.
const AFTERWARDS: &str = "2099-01-01T00:00:00Z";

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// When a copy is made: after everything its source gets during the test, the
/// comments and trash records included, which are dated by the clock.
fn copied_at() -> u64 {
    now() + 3600
}

fn before() -> String {
    audit::format_unix_secs(now() - 5000)
}

async fn instance(dir: &Path) -> AppContext {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        ..base
    }
}

fn config(dir: &Path) -> PathBuf {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.join("bucket").to_string_lossy()
        ),
    )
    .unwrap();
    config
}

/// Whether it exited 0, and what it printed.
fn fsck(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(["fsck", "--inherited-data"])
        .args(args)
        .env("GITQUARRY_CONFIG", config(dir))
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!text.contains(SECRET), "contents reached the output:\n{text}");
    (out.status.success(), text)
}

#[track_caller]
fn assert_lines(text: &str, lines: &[&str]) {
    for line in lines {
        assert!(text.contains(line), "missing {line:?} in:\n{text}");
    }
}

async fn edit_config(ctx: &AppContext, repo: &ResolvedRepo, edit: impl FnOnce(&mut RepoConfig)) {
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    edit(&mut config);
    let backend = ctx.backend();
    let stored = settings::put_repo_config(
        backend.as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    assert_eq!(stored, Cas::Ok);
}

async fn new_repo(ctx: &AppContext, name: &str, created_at: Option<u64>) -> ResolvedRepo {
    let made = repo::create(ctx, name, None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    edit_config(ctx, &made, |config| config.created_at = created_at).await;
    made
}

/// A copy as they were made before the fix: all of the source but its identity.
async fn old_copy(ctx: &AppContext, source: &ResolvedRepo, name: &str, created_at: Option<u64>) -> ResolvedRepo {
    let copy = new_repo(ctx, name, created_at).await;
    source.remote.copy_contents_to(&copy.remote, |_| true).await.unwrap();
    copy
}

async fn put_release(repo: &ResolvedRepo, release: ReleaseMeta) {
    let (_, etag) = repo.remote.get_release(&release.tag).await.unwrap();
    let stored = repo.remote.put_release(&release, etag.as_deref()).await.unwrap();
    assert_eq!(stored, Cas::Ok);
}

fn release(tag: &str, is_draft: bool) -> ReleaseMeta {
    ReleaseMeta {
        tag: tag.to_string(),
        title: SECRET.to_string(),
        notes: SECRET.to_string(),
        created_at: before(),
        created_by: "alice".to_string(),
        is_draft,
        updated_at: Some(now() - 5000),
        ..Default::default()
    }
}

async fn put_issue(ctx: &AppContext, repo: &ResolvedRepo, number: u64, created_at: &str) {
    let issue = IssueMeta {
        number,
        title: SECRET.to_string(),
        body: SECRET.to_string(),
        author: "alice".to_string(),
        created_at: created_at.to_string(),
        ..Default::default()
    };
    let stored = issues::put_issue(ctx.backend.as_ref(), &ctx.cipher, &repo.uid, &issue, None)
        .await
        .unwrap();
    assert_eq!(stored, Cas::Ok);
}

/// A repo with one published release and one entry of everything a copy
/// shouldn't get, the deleted one of its two comments included.
async fn source(ctx: &AppContext) -> ResolvedRepo {
    let source = new_repo(ctx, "team/proj", Some(now() - 10_000)).await;
    let (backend, cipher, uid) = (&ctx.backend, &ctx.cipher, &source.uid);
    put_release(&source, release("v1", false)).await;
    put_release(&source, release("v2", true)).await;
    put_release(&source, release("v0", false)).await;
    let cause = TrashCause {
        deleted_by: "alice",
        reason: SECRET,
        origin: "",
    };
    source.remote.trash_release("v0", cause).await.unwrap();

    put_issue(ctx, &source, 1, &before()).await;
    for _ in 0..2 {
        let comment = IssueComment {
            author: "alice".to_string(),
            author_uid: None,
            body: SECRET.to_string(),
            created_at: before(),
            unsettled: false,
        };
        issues::add_issue_comment(backend.as_ref(), cipher, uid, 1, &comment)
            .await
            .unwrap();
    }
    let comments = issues::list_issue_comments(backend, cipher, uid, 1).await.unwrap();
    issues::delete_issue_comment(backend.as_ref(), cipher, uid, 1, &comments[0].0)
        .await
        .unwrap();
    // By its key: only the date in it counts, and storing one takes a reader floor.
    let asked_at = u128::from(now() - 5000) * 1_000_000_000;
    let question = format!("repos/{uid}/issue-questions/1-{asked_at:032}-0123abcd.json");
    let sealed = cipher.seal(&question, b"{}", CompressionStrategy::None).unwrap();
    let _ = backend.put_cas(&question, sealed, None).await.unwrap();
    migrations::raise_reader_floor(backend.as_ref(), cipher, migrations::TIME_READER_FLOOR)
        .await
        .unwrap();
    for deleted in [false, true] {
        let key = TimeKey::new(1, &format!("{asked_at:032}-0123abc{}", u8::from(deleted))).unwrap();
        let entry = TimeEntry {
            note: SECRET.to_string(),
            ..TimeEntry::default()
        };
        let stored = issue_time::put(backend.as_ref(), cipher, uid, &key, &entry, None).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
        if deleted {
            issue_time::delete(backend.as_ref(), cipher, uid, &key).await.unwrap();
        }
    }
    let milestone = MilestoneMeta {
        number: 1,
        title: SECRET.to_string(),
        created_at: before(),
        ..Default::default()
    };
    let _ = put_milestone(backend.as_ref(), cipher, uid, &milestone, None)
        .await
        .unwrap();
    let board = Board {
        columns: vec![BoardColumn {
            name: "Doing".to_string(),
            cards: vec![BoardCard {
                id: 1,
                card: CardRef::Note(SECRET.to_string()),
            }],
            ..Default::default()
        }],
        next_card_id: 2,
    };
    let _ = put_board(backend.as_ref(), cipher, uid, &board, None).await.unwrap();
    source
}

/// Every object with its etag, so that a rewrite shows too.
async fn objects(dir: &Path) -> Vec<(String, Option<String>)> {
    let ctx = instance(dir).await;
    let mut objects = Vec::new();
    for (key, _) in ctx.backend.list_prefix("").await.unwrap() {
        let etag = ctx.backend.get(&key).await.unwrap().1;
        objects.push((key, etag));
    }
    objects.sort();
    objects
}

/// What is said of one repo: from its own line to the next repo's, the only
/// ones with a creation date.
fn section(text: &str, name: &str) -> String {
    let heading = format!(" {name} (");
    let mut lines = text
        .lines()
        .skip_while(|line| !(line.contains(&heading) && line.contains(", made ")));
    let first = lines.next().unwrap_or_else(|| panic!("{name} isn't in:\n{text}"));
    let rest = lines.take_while(|line| !line.contains(", made "));
    std::iter::once(first).chain(rest).collect::<Vec<_>>().join("\n")
}

#[tokio::test]
async fn an_old_fork_and_template_copy_are_certain_while_their_source_has_the_data() {
    let dir = tempfile::tempdir().unwrap();
    let uids = {
        let ctx = instance(dir.path()).await;
        let source = source(&ctx).await;
        let fork = old_copy(&ctx, &source, "bob/fork", Some(copied_at())).await;
        edit_config(&ctx, &fork, |config| config.forked_from = Some(source.uid.clone())).await;
        let made = old_copy(&ctx, &source, "bob/made", Some(copied_at())).await;
        [fork.uid, made.uid]
    };
    let before = objects(dir.path()).await;

    let (ok, text) = fsck(dir.path(), &[]);

    assert!(ok, "{text}");
    for (name, uid) in ["bob/fork", "bob/made"].into_iter().zip(&uids) {
        assert_lines(
            &section(&text, name),
            &[
                "[certain] 1 draft release(s), also in",
                "[certain] 1 release trash record(s), also in",
                "[certain] 1 issue(s), also in",
                "[certain] 2 issue comment(s), deleted ones included, also in",
                "[certain] 1 issue question(s), also in",
                "[certain] 2 issue time entry(ies), deleted ones included, also in",
                "[certain] 1 milestone(s), also in",
                "[likely] 1 board, with the same cards",
                &format!("repos/{uid}/releases/v2/meta.json"),
                &format!("repos/{uid}/issues/1.json"),
            ],
        );
    }
    assert_lines(
        &text,
        &[
            "2 of 3 repo(s) hold data",
            "18 certain, 2 likely",
            "Nothing was changed",
        ],
    );
    assert!(
        !text.contains("releases/v1/"),
        "a published release is the copy's:\n{text}"
    );
    assert_eq!(objects(dir.path()).await, before);
}

/// With the source purged only the dates are left, and a mirror's release is
/// not to be trusted on those. What the copy's people made since is theirs.
#[tokio::test]
async fn without_the_source_older_entries_are_likely_and_the_copys_own_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        let source = source(&ctx).await;
        let mirrored = ReleaseMeta {
            created_by: "mirror:m1".to_string(),
            ..release("v3", true)
        };
        put_release(&source, mirrored).await;
        // Drafted after the copy: it may have been a published one until then.
        let copy = old_copy(&ctx, &source, "bob/made", Some(copied_at())).await;
        let redrafted = ReleaseMeta {
            is_draft: true,
            updated_at: Some(copied_at() + 3600),
            ..release("v1", true)
        };
        put_release(&copy, redrafted).await;
        put_issue(&ctx, &copy, 2, AFTERWARDS).await;
        let own = ReleaseMeta {
            created_at: AFTERWARDS.to_string(),
            ..release("v9", true)
        };
        put_release(&copy, own).await;
        source.remote.delete_all().await.unwrap();
    }

    let (ok, text) = fsck(dir.path(), &[]);

    assert!(ok, "{text}");
    assert_lines(
        &text,
        &[
            "[likely] 1 draft release(s), older than the repo",
            "[possible] 1 draft release(s), older than the repo, but written by an external mirror",
            "[possible] 1 draft release(s), older than the repo, but it may have been a published",
            "[likely] 1 release trash record(s)",
            "[likely] 1 issue(s)",
            "[likely] 2 issue comment(s)",
            "[likely] 1 issue question(s)",
            "[likely] 2 issue time entry(ies)",
            "[likely] 1 milestone(s)",
            "[possible] 1 board, undated",
        ],
    );
    assert!(!text.contains("[certain]"), "{text}");
    assert!(!text.contains("issues/2.json"), "{text}");
    assert!(!text.contains("releases/v9/"), "{text}");
}

/// Repos from before 0.7.0 have no date in their config. This one was also
/// renamed since, and lost its fork link with its config.
#[tokio::test]
async fn a_fork_with_no_date_in_its_config_is_dated_by_the_audit_trail() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        let source = source(&ctx).await;
        edit_config(&ctx, &source, |config| config.created_at = None).await;
        old_copy(&ctx, &source, "bob/renamed", None).await;
    }
    let (ok, text) = fsck(dir.path(), &[]);
    assert!(ok, "{text}");
    assert_lines(
        &text,
        &[
            "2 repo(s) have no creation date",
            "[possible] 1 issue(s), also in another repo, with no date",
        ],
    );
    assert!(!text.contains("[certain]"), "{text}");

    {
        let ctx = instance(dir.path()).await;
        let record = async |action, target, detail: &str| {
            audit::record(
                ctx.backend.as_ref(),
                &ctx.cipher,
                "bob",
                action,
                target,
                Some(detail.to_string()),
            )
            .await;
            // Entries are ordered by their millisecond.
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };
        record("repo.fork", "bob/fork", "team/proj").await;
        let unsettled = "bob/first; old name not released: bob/fork";
        record("repo.move", "bob/fork", unsettled).await;
        record(
            "repo.batch.move",
            "bob/first",
            "plan=abc to=bob/second; new name not confirmed",
        )
        .await;
        record("repo.move", "bob/second", "bob/renamed").await;
        let not_its_own = "bob/renamed; new name taken by another repo";
        record("repo.move", "bob/other", not_its_own).await;
    }
    let (ok, text) = fsck(dir.path(), &[]);
    assert!(ok, "{text}");
    assert_lines(
        &section(&text, "bob/renamed"),
        &[
            "forked from team/proj (",
            "[certain] 1 issue(s)",
            "[certain] 1 draft release(s)",
        ],
    );
    assert_lines(&text, &["1 of 2 repo(s) hold data"]);
}

#[tokio::test]
async fn copies_made_since_the_fix_and_repos_with_their_own_issues_are_clean() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        let source = source(&ctx).await;
        let bob = OwnerRef::User(Uid::from("u-bob".to_string()));
        let fork = repo::fork(&ctx, &source, "bob/fork", None, bob, "bob", Locale::En)
            .await
            .unwrap()
            .unwrap();
        // The same number as the source's, and not the same issue.
        put_issue(&ctx, &fork, 1, AFTERWARDS).await;
    }

    let (ok, text) = fsck(dir.path(), &[]);

    assert!(ok, "{text}");
    assert_lines(&text, &["no inherited data found -- 2 repo(s) checked"]);
}

#[tokio::test]
async fn an_unreadable_entry_fails_the_check_and_the_rest_is_still_reported() {
    let dir = tempfile::tempdir().unwrap();
    let broken = {
        let ctx = instance(dir.path()).await;
        let source = source(&ctx).await;
        let copy = old_copy(&ctx, &source, "bob/made", Some(copied_at())).await;
        let broken = format!("repos/{}/issues/7.json", copy.uid);
        let _ = ctx
            .backend
            .put_cas(&broken, b"not sealed".to_vec(), None)
            .await
            .unwrap();
        broken
    };

    let (ok, text) = fsck(dir.path(), &[]);

    assert!(!ok, "{text}");
    assert_lines(&text, &[&broken, "the check is incomplete", "[certain] 1 issue(s)"]);
}

#[tokio::test]
async fn it_has_nothing_to_apply() {
    let dir = tempfile::tempdir().unwrap();
    drop(instance(dir.path()).await);
    for other in ["--apply", "--git", "--archived-credentials", "--unfinished-repos"] {
        let (ok, text) = fsck(dir.path(), &[other]);
        assert!(!ok, "{other}: {text}");
        assert_lines(&text, &["--inherited-data only reports"]);
    }
}
