//! `domain::repo::set_required_reviewers`.

use gitquarry_core::domain::repo;

#[tokio::test]
async fn set_required_reviewers_rejects_an_unknown_username() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = repo::create(
        &ctx,
        "team/proj",
        None,
        None,
        None,
        gitquarry_core::storage::entities::Visibility::Public,
    )
    .await
    .unwrap()
    .unwrap();

    assert!(
        repo::set_required_reviewers(&ctx, &resolved, "nobody", gitquarry_i18n::Locale::En)
            .await
            .is_err()
    );
    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert!(config.required_reviewers.is_empty());
}

#[tokio::test]
async fn set_required_reviewers_stores_every_real_username() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = repo::create(
        &ctx,
        "team/proj",
        None,
        None,
        None,
        gitquarry_core::storage::entities::Visibility::Public,
    )
    .await
    .unwrap()
    .unwrap();
    for username in ["alice", "bob"] {
        gitquarry_test_support::account(&ctx, username, None).await;
        let _ = repo::set_permission(
            &ctx,
            &resolved.uid,
            username,
            Some(gitquarry_core::auth::entities::Permission::Reporter),
            gitquarry_i18n::Locale::En,
        )
        .await
        .unwrap();
    }

    let (cas, reviewers) = repo::set_required_reviewers(&ctx, &resolved, "alice, bob", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    assert_eq!(cas, gitquarry_core::storage::Cas::Ok);
    assert_eq!(reviewers.len(), 2);
    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert!(config.required_reviewers.contains("alice"));
    assert!(config.required_reviewers.contains("bob"));
}

#[tokio::test]
async fn set_required_reviewers_answers_alike_for_an_unknown_and_an_ungranted_username() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = repo::create(
        &ctx,
        "team/proj",
        None,
        None,
        None,
        gitquarry_core::storage::entities::Visibility::Public,
    )
    .await
    .unwrap()
    .unwrap();
    gitquarry_test_support::account(&ctx, "dave", None).await;

    let mut errors = Vec::new();
    for name in ["nobody", "dave"] {
        let error = repo::set_required_reviewers(&ctx, &resolved, name, gitquarry_i18n::Locale::En)
            .await
            .unwrap_err();
        errors.push(format!("{error:#}").replace(name, "X"));
    }
    assert_eq!(errors[0], errors[1]);
    assert!(!errors[0].contains("no such user"), "{}", errors[0]);
    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert!(config.required_reviewers.is_empty());
}

#[tokio::test]
async fn set_required_reviewers_keeps_a_stored_reviewer_who_lost_the_grant() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = repo::create(
        &ctx,
        "team/proj",
        None,
        None,
        None,
        gitquarry_core::storage::entities::Visibility::Public,
    )
    .await
    .unwrap()
    .unwrap();
    let grant = async |name: &str, permission| {
        let _ = repo::set_permission(&ctx, &resolved.uid, name, permission, gitquarry_i18n::Locale::En)
            .await
            .unwrap();
    };
    for name in ["alice", "bob", "dave"] {
        gitquarry_test_support::account(&ctx, name, None).await;
    }
    let reporter = Some(gitquarry_core::auth::entities::Permission::Reporter);
    grant("alice", reporter).await;
    grant("bob", reporter).await;
    let _ = repo::set_required_reviewers(&ctx, &resolved, "alice", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    grant("alice", None).await;

    let (_, reviewers) = repo::set_required_reviewers(&ctx, &resolved, "alice, bob", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    assert!(reviewers.contains("alice") && reviewers.contains("bob"));
    assert!(
        repo::set_required_reviewers(&ctx, &resolved, "alice, dave", gitquarry_i18n::Locale::En)
            .await
            .is_err()
    );
}

/// Their approval would never count, so every merge would wait for good.
#[tokio::test]
async fn set_required_reviewers_refuses_a_guest() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = gitquarry_test_support::repo(&ctx, "team/proj").await;
    gitquarry_test_support::account(&ctx, "gina", None).await;
    let guest = Some(gitquarry_core::auth::entities::Permission::Guest);
    let _ = repo::set_permission(&ctx, &resolved.uid, "gina", guest, gitquarry_i18n::Locale::En)
        .await
        .unwrap();

    let refused = repo::set_required_reviewers(&ctx, &resolved, "gina", gitquarry_i18n::Locale::En).await;

    assert!(refused.is_err());
}
