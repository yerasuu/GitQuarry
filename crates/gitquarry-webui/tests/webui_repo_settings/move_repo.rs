use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::PASSWORD;

#[tokio::test]
async fn move_repo_form_lists_users_and_groups_as_namespace_options() {
    let gq = Instance::new().await;
    let (root_user, _) = gitquarry_core::auth::access::get_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, "root")
        .await
        .unwrap();
    let _ = gitquarry_core::auth::domain::group::create(
        &gq.ctx,
        "acme",
        None,
        root_user.unwrap().uid,
        None,
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap()
    .unwrap();
    let root = gq.login("root").await;
    let html = gq.get(&settings_url("settings_move"), Some(&root)).await.body;
    assert!(html.contains(r#"<option value="alice">alice</option>"#), "{html}");
    assert!(html.contains(r#"<option value="acme">acme</option>"#), "{html}");
    assert!(html.contains(r#"placeholder="alice/proj""#), "{html}");
    assert!(html.contains(r#"value="move_repo""#), "{html}");
}

/// Typing the full name is the only friction before every existing clone
/// URL breaks.
#[tokio::test]
async fn a_move_without_the_matching_name_is_refused() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .save(
            &root,
            &[
                ("conf_action", "move_repo"),
                ("reauth", PASSWORD),
                ("new_namespace", "root"),
                ("new_local_name", "proj"),
                ("confirm_name", "alice/other"),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(gq.ctx.resolve_repo(REPO).await.unwrap().is_some());
    assert!(gq.ctx.resolve_repo("root/proj").await.unwrap().is_none());
}

async fn group_owned_by(gq: &Instance, name: &str, owner: &str) {
    let (owner, _) = gitquarry_core::auth::access::get_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, owner)
        .await
        .unwrap();
    let _ = gitquarry_core::auth::domain::group::create(
        &gq.ctx,
        name,
        None,
        owner.unwrap().uid,
        None,
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap()
    .unwrap();
}

async fn move_to(gq: &Instance, session: &Session, namespace: &str) -> Page {
    gq.save(
        session,
        &[
            ("conf_action", "move_repo"),
            ("reauth", PASSWORD),
            ("new_namespace", namespace),
            ("new_local_name", "proj"),
            ("confirm_name", REPO),
        ],
    )
    .await
}

/// The refusal for a namespace the actor may not use, with the namespace
/// itself cut out so an existing and a missing one can be compared.
fn refusal(page: &Page, namespace: &str) -> String {
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let message = [gitquarry_i18n::Locale::Es, gitquarry_i18n::Locale::En]
        .into_iter()
        .map(|locale| gitquarry_i18n::shared::repo::move_target_not_allowed(locale, namespace))
        .find(|m| page.body.contains(m.as_str()))
        .unwrap_or_else(|| panic!("no refusal for {namespace}: {}", page.body));
    message.replace(namespace, "_")
}

#[tokio::test]
async fn an_owner_cannot_move_a_repo_into_another_users_namespace_or_a_group_they_do_not_manage() {
    let gq = Instance::new().await;
    gq.user("bob", false).await;
    group_owned_by(&gq, "theirs", "bob").await;
    let alice = gq.login("alice").await;

    let into_user = refusal(&move_to(&gq, &alice, "bob").await, "bob");
    let into_group = refusal(&move_to(&gq, &alice, "theirs").await, "theirs");
    let into_nothing = refusal(&move_to(&gq, &alice, "ghost").await, "ghost");

    assert_eq!(into_user, into_nothing);
    assert_eq!(into_group, into_nothing);
    assert!(gq.ctx.resolve_repo(REPO).await.unwrap().is_some());
    assert!(gq.ctx.resolve_repo("bob/proj").await.unwrap().is_none());
    assert!(gq.ctx.resolve_repo("theirs/proj").await.unwrap().is_none());
}

#[tokio::test]
async fn an_owner_can_move_a_repo_into_a_group_they_manage() {
    let gq = Instance::new().await;
    group_owned_by(&gq, "mine", "alice").await;
    let alice = gq.login("alice").await;

    let page = move_to(&gq, &alice, "mine").await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(gq.ctx.resolve_repo("mine/proj").await.unwrap().is_some());
    assert!(gq.ctx.resolve_repo(REPO).await.unwrap().is_none());
}

/// A repo-level `Owner` who doesn't own the namespace may still rename the
/// repo inside it: the owner doesn't change.
#[tokio::test]
async fn a_repo_owner_can_rename_inside_a_namespace_they_do_not_own() {
    let gq = Instance::new().await;
    gq.user_with_perm("carol", gitquarry_core::auth::entities::Permission::Owner)
        .await;
    let carol = gq.login("carol").await;

    let page = gq
        .save(
            &carol,
            &[
                ("conf_action", "move_repo"),
                ("reauth", PASSWORD),
                ("new_namespace", "alice"),
                ("new_local_name", "renamed"),
                ("confirm_name", REPO),
            ],
        )
        .await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(gq.ctx.resolve_repo("alice/renamed").await.unwrap().is_some());
}

/// The `repo.move` entries on the instance: actor, old name and detail.
async fn audited_moves(gq: &Instance) -> Vec<(String, String, Option<String>)> {
    gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.action == "repo.move")
        .map(|entry| (entry.actor, entry.target, entry.detail))
        .collect()
}

#[tokio::test]
async fn a_move_is_audited_even_if_the_old_name_stays_taken() {
    for (releases, status, note) in [
        (true, StatusCode::SEE_OTHER, ""),
        (false, StatusCode::OK, "; old name not released: alice/proj"),
    ] {
        let mut gq = Instance::new().await;
        gq.user("bob", false).await;
        if !releases {
            gq.refuse_deletes(".conf/index/repo-name/");
        }
        let root = gq.login("root").await;

        let page = move_to(&gq, &root, "bob").await;

        assert_eq!(page.status, status, "{}", page.body);
        assert_eq!(page.body.contains("released"), !releases, "{}", page.body);
        assert!(gq.ctx.resolve_repo("bob/proj").await.unwrap().is_some());
        let entry = ("root".to_string(), REPO.to_string(), Some(format!("bob/proj{note}")));
        assert_eq!(audited_moves(&gq).await, [entry]);
    }
}

#[tokio::test]
async fn a_refused_move_is_not_audited() {
    let gq = Instance::new().await;
    let alice = gq.login("alice").await;

    let page = move_to(&gq, &alice, "ghost").await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(audited_moves(&gq).await, []);
}

#[tokio::test]
async fn an_admin_can_move_a_repo_into_another_users_namespace() {
    let gq = Instance::new().await;
    gq.user("bob", false).await;
    let root = gq.login("root").await;

    let page = move_to(&gq, &root, "bob").await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(gq.ctx.resolve_repo("bob/proj").await.unwrap().is_some());
}

/// The settings GET is admin-only, so a non-admin sees the move form when a
/// refused move re-renders it.
async fn refused_move_page(gq: &Instance, session: &Session) -> String {
    let page = gq
        .save(
            session,
            &[
                ("conf_action", "move_repo"),
                ("reauth", PASSWORD),
                ("new_namespace", "alice"),
                ("new_local_name", "proj"),
                ("confirm_name", "wrong/name"),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

/// The form must not list namespaces the submit would refuse, which would
/// otherwise reveal every user and group on the instance.
#[tokio::test]
async fn the_move_form_offers_a_non_admin_only_the_destinations_they_may_use() {
    let gq = Instance::new().await;
    gq.user("bob", false).await;
    group_owned_by(&gq, "mine", "alice").await;
    group_owned_by(&gq, "theirs", "bob").await;
    let alice = gq.login("alice").await;

    let html = refused_move_page(&gq, &alice).await;

    assert!(html.contains(r#"<option value="alice""#), "{html}");
    assert!(html.contains(r#"<option value="mine""#), "{html}");
    for hidden in ["bob", "theirs", "root"] {
        assert!(!html.contains(&format!(r#"<option value="{hidden}">"#)), "{html}");
    }
}

/// A rename inside the repo's own namespace stays possible for a repo-level
/// `Owner` who manages nothing there, so that option must remain; their own
/// namespace must not, since they may not take the repo out of `alice`.
#[tokio::test]
async fn the_move_form_keeps_the_current_namespace_for_a_repo_owner() {
    let gq = Instance::new().await;
    gq.user_with_perm("carol", gitquarry_core::auth::entities::Permission::Owner)
        .await;
    let carol = gq.login("carol").await;

    let html = refused_move_page(&gq, &carol).await;

    assert!(html.contains(r#"<option value="alice""#), "{html}");
    assert!(!html.contains(r#"<option value="carol""#), "{html}");
    assert!(!html.contains(r#"<option value="root">"#), "{html}");
}

/// The refusal re-renders the settings page with its reason instead of the
/// generic error page, and claims nothing.
#[tokio::test]
async fn a_deleted_repo_cannot_be_moved() {
    let gq = Instance::new().await;
    let resolved = gq.resolved().await;
    gitquarry_core::domain::repo::delete(&gq.ctx, &resolved, REPO)
        .await
        .unwrap();
    let root = gq.login("root").await;

    let page = move_to(&gq, &root, "root").await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("restore it first"), "{}", page.body);
    assert!(gq.ctx.resolve_repo("root/proj").await.unwrap().is_none());
    assert!(gq.ctx.resolve_repo(REPO).await.unwrap().is_some());
}

async fn set_quota_and_size(gq: &Instance, username: &str, quota_bytes: u64, repo_bytes: u64) {
    let _ = gitquarry_core::auth::domain::user::set_storage_quota(
        &gq.ctx,
        username,
        Some(quota_bytes),
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let resolved = gq.resolved().await;
    let (config, etag) = resolved.remote.get_repo_config().await.unwrap();
    let _ = gitquarry_core::storage::settings::put_repo_config(
        gq.ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &gitquarry_core::storage::entities::RepoConfig {
            pack_bytes: repo_bytes,
            ..config
        },
        etag.as_deref(),
        &gq.ctx.cipher,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_move_into_a_namespace_without_room_for_the_repo_is_refused() {
    let gq = Instance::new().await;
    gq.user("bob", false).await;
    set_quota_and_size(&gq, "bob", 100, 500).await;
    let root = gq.login("root").await;

    let page = move_to(&gq, &root, "bob").await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        [gitquarry_i18n::Locale::Es, gitquarry_i18n::Locale::En]
            .into_iter()
            .any(|locale| page
                .body
                .contains(&gitquarry_i18n::shared::repo::move_over_quota(locale, 500))),
        "{}",
        page.body
    );
    assert!(gq.ctx.resolve_repo("bob/proj").await.unwrap().is_none());
    assert!(gq.ctx.resolve_repo(REPO).await.unwrap().is_some());
}

#[tokio::test]
async fn a_move_to_a_group_with_all_the_repos_it_may_have_is_refused_but_for_an_admin() {
    let mut gq = Instance::new().await;
    group_owned_by(&gq, "acme", "alice").await;
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&gq.ctx, "acme")
        .await
        .unwrap();
    let private = gitquarry_core::storage::entities::Visibility::Private;
    gitquarry_core::domain::repo::create(&gq.ctx, "acme/one", None, owner, None, private)
        .await
        .unwrap()
        .unwrap();
    gq.limit_repos(1);

    let alice = gq.login("alice").await;
    let page = move_to(&gq, &alice, "acme").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        [gitquarry_i18n::Locale::Es, gitquarry_i18n::Locale::En]
            .into_iter()
            .any(|locale| page
                .body
                .contains(&gitquarry_i18n::shared::repo::too_many_repos(locale, "acme", 1))),
        "{}",
        page.body
    );
    assert!(gq.ctx.resolve_repo("acme/proj").await.unwrap().is_none());

    let root = gq.login("root").await;
    let page = move_to(&gq, &root, "acme").await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(gq.ctx.resolve_repo("acme/proj").await.unwrap().is_some());
}

#[tokio::test]
async fn a_rename_inside_the_namespace_ignores_its_quota() {
    let gq = Instance::new().await;
    set_quota_and_size(&gq, "alice", 100, 500).await;
    let alice = gq.login("alice").await;

    let page = gq
        .save(
            &alice,
            &[
                ("conf_action", "move_repo"),
                ("reauth", PASSWORD),
                ("new_namespace", "alice"),
                ("new_local_name", "renamed"),
                ("confirm_name", REPO),
            ],
        )
        .await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(gq.ctx.resolve_repo("alice/renamed").await.unwrap().is_some());
}

const GROUP_REPO: &str = "org/secret";

/// `org/secret`, in a group `bob` owns, with `mallory` holding only a
/// repo-level `Owner` grant on it.
async fn group_repo(gq: &Instance) {
    gq.user("bob", false).await;
    gq.user("mallory", false).await;
    group_owned_by(gq, "org", "bob").await;
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&gq.ctx, "org")
        .await
        .unwrap();
    gitquarry_core::domain::repo::create(
        &gq.ctx,
        GROUP_REPO,
        None,
        owner,
        None,
        gitquarry_core::storage::entities::Visibility::Public,
    )
    .await
    .unwrap()
    .unwrap();
    let uid = gq.ctx.resolve_repo(GROUP_REPO).await.unwrap().unwrap().uid;
    let _ = gitquarry_core::domain::repo::set_permission(
        &gq.ctx,
        &uid,
        "mallory",
        Some(gitquarry_core::auth::entities::Permission::Owner),
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
}

async fn move_group_repo(gq: &Instance, session: &Session, namespace: &str, local_name: &str) -> Page {
    gq.post(
        &format!("/{GROUP_REPO}"),
        session,
        &[
            ("conf_action", "move_repo"),
            ("reauth", PASSWORD),
            ("new_namespace", namespace),
            ("new_local_name", local_name),
            ("confirm_name", GROUP_REPO),
        ],
    )
    .await
}

fn refused_out_of(page: &Page, namespace: &str) {
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        [gitquarry_i18n::Locale::Es, gitquarry_i18n::Locale::En]
            .into_iter()
            .any(|locale| page
                .body
                .contains(&gitquarry_i18n::shared::repo::move_out_not_allowed(locale, namespace))),
        "{}",
        page.body
    );
}

/// The group would lose the repo to whoever holds a repo-level `Owner`
/// grant on it. The refusal names only the source, so it reads the same
/// whether the destination exists or not.
#[tokio::test]
async fn a_repo_owner_who_does_not_manage_the_group_cannot_move_its_repo_out() {
    let gq = Instance::new().await;
    group_repo(&gq).await;
    let mallory = gq.login("mallory").await;

    let into_own = move_group_repo(&gq, &mallory, "mallory", "secret").await;
    let into_nothing = move_group_repo(&gq, &mallory, "ghost", "secret").await;

    refused_out_of(&into_own, "org");
    refused_out_of(&into_nothing, "org");
    assert!(!into_own.body.contains("mallory/secret"), "{}", into_own.body);
    assert!(!into_nothing.body.contains("ghost"), "{}", into_nothing.body);
    assert!(gq.ctx.resolve_repo(GROUP_REPO).await.unwrap().is_some());
    assert!(gq.ctx.resolve_repo("mallory/secret").await.unwrap().is_none());
}

#[tokio::test]
async fn a_repo_owner_who_does_not_manage_the_group_can_still_rename_inside_it() {
    let gq = Instance::new().await;
    group_repo(&gq).await;
    let mallory = gq.login("mallory").await;

    let page = move_group_repo(&gq, &mallory, "org", "renamed").await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(gq.ctx.resolve_repo("org/renamed").await.unwrap().is_some());
    assert!(gq.ctx.resolve_repo(GROUP_REPO).await.unwrap().is_none());
}

#[tokio::test]
async fn the_group_manager_can_move_its_repo_out() {
    let gq = Instance::new().await;
    group_repo(&gq).await;
    let bob = gq.login("bob").await;

    let page = move_group_repo(&gq, &bob, "bob", "secret").await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(gq.ctx.resolve_repo("bob/secret").await.unwrap().is_some());
    assert!(gq.ctx.resolve_repo(GROUP_REPO).await.unwrap().is_none());
}

#[tokio::test]
async fn the_group_manager_still_cannot_move_its_repo_where_they_may_not() {
    let gq = Instance::new().await;
    group_repo(&gq).await;
    let bob = gq.login("bob").await;

    let page = move_group_repo(&gq, &bob, "mallory", "secret").await;

    refusal(&page, "mallory");
    assert!(gq.ctx.resolve_repo(GROUP_REPO).await.unwrap().is_some());
}

#[tokio::test]
async fn an_admin_can_move_a_group_repo_out() {
    let gq = Instance::new().await;
    group_repo(&gq).await;
    let root = gq.login("root").await;

    let page = move_group_repo(&gq, &root, "mallory", "secret").await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(gq.ctx.resolve_repo("mallory/secret").await.unwrap().is_some());
}

/// The move form re-rendered for a repo-level `Owner` offers only the
/// group the repo already lives in.
#[tokio::test]
async fn the_move_form_offers_a_group_repos_owner_only_its_group() {
    let gq = Instance::new().await;
    group_repo(&gq).await;
    let mallory = gq.login("mallory").await;

    let page = gq
        .post(
            &format!("/{GROUP_REPO}"),
            &mallory,
            &[
                ("conf_action", "move_repo"),
                ("reauth", PASSWORD),
                ("new_namespace", "org"),
                ("new_local_name", "secret"),
                ("confirm_name", "wrong/name"),
            ],
        )
        .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(r#"<option value="org""#), "{}", page.body);
    assert!(!page.body.contains(r#"<option value="mallory""#), "{}", page.body);
}

async fn move_dropping_grants(gq: &Instance, session: &Session, drop_grants: bool) -> Page {
    let mut fields = vec![
        ("conf_action", "move_repo"),
        ("reauth", PASSWORD),
        ("new_namespace", "root"),
        ("new_local_name", "proj"),
        ("confirm_name", REPO),
    ];
    if drop_grants {
        fields.push(("drop_grants", "1"));
    }
    gq.save(session, &fields).await
}

/// What `username` was given on the repo `uid` itself.
async fn held(gq: &Instance, username: &str, uid: &Uid) -> Option<Permission> {
    let (user, _) = gitquarry_core::auth::access::get_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, username)
        .await
        .unwrap();
    user.unwrap().repos.get(uid).copied()
}

async fn audited(gq: &Instance, action: &str) -> Vec<String> {
    gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.action == action)
        .map(|e| format!("{} {} {}", e.actor, e.target, e.detail.unwrap_or_default()))
        .collect()
}

#[tokio::test]
async fn the_move_form_offers_to_drop_the_grants() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;

    let html = gq.get(&settings_url("settings_move"), Some(&root)).await.body;

    assert!(
        html.contains(r#"<input type="checkbox" name="drop_grants" value="1">"#),
        "{html}"
    );
}

#[tokio::test]
async fn a_move_drops_the_grants_only_when_asked_to() {
    for drop_grants in [false, true] {
        let gq = Instance::new().await;
        gq.user_with_perm("carol", Permission::Developer).await;
        let uid = gq.resolved().await.uid;
        let root = gq.login("root").await;

        let page = move_dropping_grants(&gq, &root, drop_grants).await;

        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        assert!(gq.ctx.resolve_repo("root/proj").await.unwrap().is_some());
        let kept = (!drop_grants).then_some(Permission::Developer);
        assert_eq!(held(&gq, "carol", &uid).await, kept, "drop_grants={drop_grants}");
        let entries = audited(&gq, "repo.batch.move").await;
        if drop_grants {
            assert_eq!(entries.len(), 1, "{entries:?}");
            assert!(entries[0].starts_with("root root/proj plan="), "{entries:?}");
            assert!(entries[0].ends_with(" grants=dropped"), "{entries:?}");
        } else {
            assert_eq!(entries, Vec::<String>::new());
        }
    }
}

#[tokio::test]
async fn grants_that_stay_after_a_move_are_reported() {
    let mut gq = Instance::new().await;
    gq.user_with_perm("carol", Permission::Developer).await;
    let uid = gq.resolved().await.uid;
    let root = gq.login("root").await;
    gq.contest_writes(".conf/users/carol");

    let page = move_dropping_grants(&gq, &root, true).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains("not every permission on it could be removed"),
        "{}",
        page.body
    );
    assert!(gq.ctx.resolve_repo("root/proj").await.unwrap().is_some());
    assert_eq!(held(&gq, "carol", &uid).await, Some(Permission::Developer));
    let entries = audited(&gq, "repo.batch.move").await;
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(entries[0].ends_with(" grants=left"), "{entries:?}");
}

/// A record that can't be read may hold a grant, which the move would leave
/// behind without saying so.
#[tokio::test]
async fn a_move_dropping_grants_is_refused_while_a_user_record_cannot_be_read() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let created = s3db::Collection::new_owned(".conf/users".to_string())
        .put(gq.ctx.backend().as_ref(), &gq.ctx.cipher, "ghost", &"not a user", None)
        .await
        .unwrap();
    assert_eq!(created, s3db::Cas::Ok);

    let page = move_dropping_grants(&gq, &root, true).await;

    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
    assert!(gq.ctx.resolve_repo(REPO).await.unwrap().is_some());
    assert!(gq.ctx.resolve_repo("root/proj").await.unwrap().is_none());
}
