//! `max_repos_per_account`: what counts for an account, and that no way of
//! getting one more repo goes past it, however many are tried at once.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::remote_fork::{SeedFromRemote, seed_from_remote};
use gitquarry_core::domain::repo;
use gitquarry_core::repo_quota::{TooManyRepos, exempt_if};
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::settings::{claimed_repo_names, put_repo_config};
use gitquarry_i18n::Locale;
use gitquarry_test_support::account;
use gitquarry_test_support::leaving_client::HeldWrite;
use gitquarry_test_support::namespaces::{group_of, owned_repo};
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;

fn limited(root: &Path, limit: u32) -> AppContext {
    AppContext {
        max_repos_per_account: NonZeroU32::new(limit),
        ..gitquarry_test_support::ctx(root)
    }
}

/// Another instance over the bucket of `ctx`, with the same limit.
fn another(ctx: &AppContext, root: &Path) -> AppContext {
    AppContext {
        backend: Arc::clone(&ctx.backend),
        max_repos_per_account: ctx.max_repos_per_account,
        ..gitquarry_test_support::ctx(root)
    }
}

async fn create(ctx: &AppContext, full_name: &str) -> anyhow::Result<Option<ResolvedRepo>> {
    let owner = repo::namespace_owner(ctx, full_name).await.unwrap();
    repo::create(ctx, full_name, None, owner, None, Visibility::Private).await
}

#[track_caller]
fn assert_too_many<T>(made: anyhow::Result<T>, account: &str, limit: u32) {
    let err = made.err().expect("it went over the limit");
    let refused = err.downcast_ref::<TooManyRepos>().expect("refused for the limit");
    assert_eq!((refused.account.as_str(), refused.limit), (account, limit));
}

#[tokio::test]
async fn nothing_is_limited_or_written_down_without_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    account(&ctx, "alice", None).await;
    for n in 0..5 {
        create(&ctx, &format!("alice/r{n}")).await.unwrap().unwrap();
    }
    let kept = ctx.backend.list_prefix(".conf/index/repo-creations/").await.unwrap();
    assert!(kept.is_empty(), "{kept:?}");
}

#[tokio::test]
async fn a_repo_past_the_limit_is_refused_and_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = limited(dir.path(), 2);
    // `alice2` only starts like `alice`: neither counts for the other.
    for username in ["alice", "alice2"] {
        account(&ctx, username, None).await;
        create(&ctx, &format!("{username}/one")).await.unwrap().unwrap();
        create(&ctx, &format!("{username}/two")).await.unwrap().unwrap();
        let before = ctx.backend.list_prefix("repos/").await.unwrap();

        assert_too_many(create(&ctx, &format!("{username}/three")).await, username, 2);

        assert_eq!(ctx.backend.list_prefix("repos/").await.unwrap(), before);
    }
    let names = claimed_repo_names(ctx.backend.as_ref()).await.unwrap();
    assert_eq!(names, ["alice/one", "alice/two", "alice2/one", "alice2/two"]);
    // The name says why better than the limit does.
    assert!(create(&ctx, "alice/two").await.unwrap().is_none());
}

/// Deleting makes no room, or a deleted repo could be brought back past the
/// limit, and the bucket filled with others.
#[tokio::test]
async fn a_deleted_repo_counts_until_it_is_purged() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = limited(dir.path(), 1);
    account(&ctx, "alice", None).await;
    let one = create(&ctx, "alice/one").await.unwrap().unwrap();

    repo::delete(&ctx, &one, "alice/one").await.unwrap();
    assert_too_many(create(&ctx, "alice/two").await, "alice", 1);
    repo::restore(&ctx, &one).await.unwrap();

    repo::delete(&ctx, &one, "alice/one").await.unwrap();
    repo::purge(&ctx, &one, "alice/one").await.unwrap();
    create(&ctx, "alice/two").await.unwrap().unwrap();
}

#[tokio::test]
async fn a_top_level_group_counts_with_its_subgroups_and_apart_from_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = limited(dir.path(), 2);
    let alice = account(&ctx, "alice", None).await;
    let acme = group_of(&ctx, &alice.uid, "acme", None).await;
    let web = group_of(&ctx, &alice.uid, "web", Some(&acme)).await;
    group_of(&ctx, &alice.uid, "old", Some(&web)).await;

    create(&ctx, "acme/one").await.unwrap().unwrap();
    create(&ctx, "acme/web/old/two").await.unwrap().unwrap();
    for name in ["acme/three", "acme/web/three", "acme/web/old/three"] {
        assert_too_many(create(&ctx, name).await, "acme", 2);
    }
    create(&ctx, "alice/one").await.unwrap().unwrap();
}

#[tokio::test]
async fn copies_are_refused_past_the_limit_before_anything_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = limited(dir.path(), 1);
    let alice = OwnerRef::User(account(&ctx, "alice", None).await.uid);
    account(&ctx, "bob", None).await;
    let source = create(&ctx, "bob/lib").await.unwrap().unwrap();
    let (config, etag) = source.remote.get_repo_config().await.unwrap();
    let config = RepoConfig {
        is_template: true,
        ..config
    };
    let _ = put_repo_config(
        ctx.backend.as_ref(),
        source.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();

    let forked = repo::fork(&ctx, &source, "alice/one", None, alice.clone(), "alice", Locale::En).await;
    forked.unwrap().unwrap();

    let forked = repo::fork(&ctx, &source, "alice/two", None, alice.clone(), "alice", Locale::En).await;
    assert_too_many(forked, "alice", 1);
    let made = repo::create_from_template(&ctx, &source, "alice/two", None, alice.clone(), "alice", Locale::En).await;
    assert_too_many(made, "alice", 1);
    // Nothing listens there: it would fail otherwise if it were asked.
    let seed = SeedFromRemote {
        source_git_base_url: "http://127.0.0.1:1",
        source_repo_name: "acme/demo",
        dest_full_name: "alice/two",
        dest_owner: alice,
        description: None,
        peer_label: "instance-b",
        acting_username: "alice",
        guard: None,
    };
    assert_too_many(seed_from_remote(&ctx, seed, Locale::En).await, "alice", 1);
}

#[tokio::test]
async fn a_move_counts_for_the_account_it_goes_to() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = limited(dir.path(), 1);
    let alice = account(&ctx, "alice", None).await;
    let acme = group_of(&ctx, &alice.uid, "acme", None).await;
    group_of(&ctx, &alice.uid, "web", Some(&acme)).await;
    let mine = create(&ctx, "alice/one").await.unwrap().unwrap();
    let theirs = create(&ctx, "acme/one").await.unwrap().unwrap();
    let owner = async |name| repo::namespace_owner(&ctx, name).await.unwrap().unwrap();

    let to_acme = owner("acme/web/two").await;
    let moved = repo::rename(&ctx, &mine, "alice/one", "acme/web/two", to_acme, None, Locale::Es).await;
    let refused = moved.unwrap_err().to_string();
    let limit = gitquarry_i18n::shared::repo::too_many_repos(Locale::Es, "acme", 1);
    assert_eq!(refused, limit);
    assert!(ctx.resolve_repo("alice/one").await.unwrap().is_some());

    // Inside an account, in it or between its groups, nothing is added.
    let same = owner("alice/one").await;
    let renamed = repo::rename(&ctx, &mine, "alice/one", "alice/two", same, None, Locale::En).await;
    renamed.unwrap().unwrap();
    let to_web = owner("acme/web/one").await;
    let moved = repo::rename(&ctx, &theirs, "acme/one", "acme/web/one", to_web, None, Locale::En).await;
    moved.unwrap().unwrap();

    // Moving out makes room, and the former name doesn't take it.
    repo::delete(&ctx, &theirs, "acme/web/one").await.unwrap();
    repo::purge(&ctx, &theirs, "acme/web/one").await.unwrap();
    let to_acme = owner("acme/two").await;
    let moved = repo::rename(&ctx, &mine, "alice/two", "acme/two", to_acme, None, Locale::En).await;
    moved.unwrap().unwrap();
    create(&ctx, "alice/three").await.unwrap().unwrap();
}

#[tokio::test]
async fn an_admin_is_held_to_no_limit_but_what_they_make_counts() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = limited(dir.path(), 1);
    account(&ctx, "alice", None).await;

    for name in ["alice/one", "alice/two"] {
        exempt_if(true, create(&ctx, name)).await.unwrap().unwrap();
    }

    assert_too_many(exempt_if(false, create(&ctx, "alice/three")).await, "alice", 1);
}

/// A creation cut half-way leaves its claim on the name. It is no repo, so it
/// must not cost the account one for ever.
#[tokio::test]
async fn a_claim_with_no_repo_behind_it_does_not_count() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = limited(dir.path(), 1);
    account(&ctx, "alice", None).await;
    ctx.create_repo("alice/cut").await.unwrap().unwrap();

    create(&ctx, "alice/one").await.unwrap().unwrap();
    assert_too_many(create(&ctx, "alice/two").await, "alice", 1);
}

/// Repos with no namespace, which a push can make, share one count.
#[tokio::test]
async fn repos_with_no_namespace_count_together() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = limited(dir.path(), 1);
    create(&ctx, "one").await.unwrap().unwrap();
    assert_too_many(create(&ctx, "two").await, "-", 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn creations_at_once_in_two_instances_reach_the_limit_and_no_further() {
    const LIMIT: u32 = 5;
    let dir = tempfile::tempdir().unwrap();
    let ctx = limited(&dir.path().join("one"), LIMIT);
    account(&ctx, "alice", None).await;
    let instances = [another(&ctx, &dir.path().join("two")), ctx].map(Arc::new);

    let tries: Vec<_> = (0..16)
        .map(|n| {
            let ctx = Arc::clone(&instances[n % 2]);
            tokio::spawn(async move { create(&ctx, &format!("alice/r{n}")).await })
        })
        .collect();
    let mut made = 0;
    for tried in tries {
        match tried.await.unwrap() {
            Ok(created) => made += u32::from(created.is_some()),
            Err(e) => assert!(e.is::<TooManyRepos>(), "{e:#}"),
        }
    }

    assert_eq!(made, LIMIT);
    let names = claimed_repo_names(instances[0].backend.as_ref()).await.unwrap();
    assert_eq!(names.len(), LIMIT as usize, "{names:?}");
}

/// Until its last write a repo is only a claim, like the one a cut creation
/// leaves, so another instance has to be told that it is coming.
#[tokio::test]
async fn a_creation_under_way_counts_for_another_instance_and_a_failed_one_no_more() {
    let dir = tempfile::tempdir().unwrap();
    let base = limited(&dir.path().join("one"), 1);
    account(&base, "alice", None).await;
    let elsewhere = another(&base, &dir.path().join("two"));
    let held = HeldWrite::over(Arc::clone(&base.backend));
    let ctx = AppContext {
        backend: held.clone(),
        ..base
    };

    held.arm("/.conf/config.json");
    let (made, ()) = tokio::join!(create(&ctx, "alice/one"), async {
        held.reached().await;
        assert_too_many(create(&elsewhere, "alice/two").await, "alice", 1);
        held.let_go();
    });
    let one = made.unwrap().unwrap();
    repo::delete(&ctx, &one, "alice/one").await.unwrap();
    repo::purge(&ctx, &one, "alice/one").await.unwrap();

    // A name that is taken ends a creation that was already counted.
    account(&elsewhere, "bob", None).await;
    owned_repo(&elsewhere, "bob/one").await;
    assert!(create(&elsewhere, "bob/one").await.unwrap().is_none());
    create(&elsewhere, "alice/two").await.unwrap().unwrap();
}

#[tokio::test]
async fn a_limit_below_what_an_account_has_only_stops_new_repos() {
    let dir = tempfile::tempdir().unwrap();
    let unlimited = gitquarry_test_support::ctx(&dir.path().join("one"));
    account(&unlimited, "alice", None).await;
    for n in 0..3 {
        create(&unlimited, &format!("alice/r{n}")).await.unwrap().unwrap();
    }
    let ctx = AppContext {
        max_repos_per_account: NonZeroU32::new(1),
        ..another(&unlimited, &dir.path().join("two"))
    };

    assert_too_many(create(&ctx, "alice/r3").await, "alice", 1);
    let repo = ctx.resolve_repo("alice/r0").await.unwrap().unwrap();
    repo::delete(&ctx, &repo, "alice/r0").await.unwrap();
    repo::restore(&ctx, &repo).await.unwrap();
}
