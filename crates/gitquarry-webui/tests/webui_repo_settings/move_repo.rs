use crate::support::*;
use axum::http::StatusCode;

#[tokio::test]
async fn move_repo_form_lists_users_and_groups_as_namespace_options() {
    let gq = Instance::new().await;
    let (root_user, _) = gitquarry_core::auth::access::get_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, "root")
        .await
        .unwrap();
    gitquarry_core::auth::domain::group::create(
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
    gitquarry_core::auth::domain::group::create(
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
                ("new_namespace", "alice"),
                ("new_local_name", "renamed"),
                ("confirm_name", REPO),
            ],
        )
        .await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(gq.ctx.resolve_repo("alice/renamed").await.unwrap().is_some());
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
