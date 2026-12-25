//! `/_group/<path>`, driven through `webui::router`: groups, members and
//! repos are seeded through `gitquarry-core`'s own domain API, viewers log
//! in with a real password.

use axum::http::{HeaderMap, StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::Group;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session};
use std::sync::Arc;

/// The page's own content, without the topbar/footer every page shares
/// — the topbar links `/_groups` and names the viewer on every page.
fn main_of(page: &Page) -> &str {
    let start = page.body.find("<main").expect("no <main>");
    let end = page.body.find("</main>").expect("no </main>");
    &page.body[start..end]
}

struct Instance {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    app: axum::Router,
}

impl Instance {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        Self { _dir: dir, ctx, app }
    }

    async fn user(&self, username: &str) -> Uid {
        gitquarry_test_support::user(&self.ctx, username, false).await;
        access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap()
            .0
            .unwrap()
            .uid
    }

    async fn group(&self, segment: &str, creator: &Uid, parent: Option<&Group>) -> Group {
        let _ = group::create(&self.ctx, segment, None, creator.clone(), parent, Locale::En)
            .await
            .unwrap()
            .unwrap();
        let name = parent.map_or(segment.to_string(), |p| format!("{}/{segment}", p.name));
        access::get_group(self.ctx.backend().as_ref(), &self.ctx.cipher, &name)
            .await
            .unwrap()
            .0
            .unwrap()
    }

    async fn add_member(&self, group_name: &str, username: &str, permission: &str) {
        let (mut group, etag) = access::get_group(self.ctx.backend().as_ref(), &self.ctx.cipher, group_name)
            .await
            .unwrap();
        let group = group.as_mut().unwrap();
        group::set_member(&self.ctx, group, username, permission, Locale::En)
            .await
            .unwrap();
        let _ = access::put_group(self.ctx.backend().as_ref(), &self.ctx.cipher, group, etag.as_deref())
            .await
            .unwrap();
    }

    async fn repo(&self, full_name: &str, owner: &Group, visibility: Visibility) {
        let owner = Some(OwnerRef::Group(owner.uid.clone()));
        gitquarry_core::domain::repo::create(&self.ctx, full_name, None, owner, None, visibility)
            .await
            .unwrap()
            .unwrap();
    }

    async fn get(&self, path: &str, session: Option<&str>) -> Page {
        let page = Session::get_as(&self.app, path, session).await;
        assert_eq!(page.status, StatusCode::OK, "GET {path}: {}", page.body);
        page
    }

    /// The `web-session` cookie of a real password login.
    async fn login(&self, username: &str) -> String {
        Session::login(&self.app, username).await.cookie
    }
}

#[tokio::test]
async fn renders_the_groups_repos_and_subgroups() {
    let gq = Instance::new().await;
    let alice = gq.user("alice").await;
    let acme = gq.group("acme", &alice, None).await;
    gq.group("team", &alice, Some(&acme)).await;
    gq.repo("acme/web", &acme, Visibility::Public).await;

    let session = gq.login("alice").await;
    let page = gq.get("/_group/acme", Some(&session)).await;
    assert!(main_of(&page).contains(r#"href="/acme/web""#), "{}", page.body);
    assert!(main_of(&page).contains(r#"href="/_group/acme/team""#), "{}", page.body);
}

/// `page` with `name` and the avatar generated from it, the only parts drawn
/// from the requested name, masked out.
fn without_name(page: &Page, name: &str) -> String {
    let body = match page.body.split_once("<h3><svg") {
        Some((before, rest)) => {
            let (_, after) = rest.split_once("</svg>").expect("unclosed identicon");
            format!("{before}{after}")
        }
        None => page.body.clone(),
    };
    body.replace(name, "NAME")
}

/// `headers` without the length, which follows the generated avatar's.
fn without_length(page: &Page) -> HeaderMap {
    let mut headers = page.headers.clone();
    headers.remove(header::CONTENT_LENGTH);
    headers
}

/// Any difference between the two would tell whether a group exists. The
/// group holds a public repo too: that repo is open to anyone, the group
/// isn't.
#[tokio::test]
async fn a_group_the_viewer_is_not_in_answers_exactly_like_an_unknown_name() {
    let gq = Instance::new().await;
    let alice = gq.user("alice").await;
    gq.user("carol").await;
    let acme = gq.group("acme", &alice, None).await;
    gq.group("team", &alice, Some(&acme)).await;
    gq.repo("acme/web", &acme, Visibility::Public).await;
    gq.repo("acme/secret", &acme, Visibility::Private).await;

    let carol = gq.login("carol").await;
    for session in [None, Some(carol.as_str())] {
        for (hidden, unknown, status) in [
            ("/_group/acme", "/_group/nope", StatusCode::NOT_FOUND),
            ("/_group/acme/team", "/_group/nope/team", StatusCode::NOT_FOUND),
            ("/_group/acme/team", "/_group/acme/nope", StatusCode::NOT_FOUND),
            ("/_profile/acme", "/_profile/nope", StatusCode::OK),
            ("/_profile/acme%2Fteam", "/_profile/nope%2Fteam", StatusCode::OK),
            (
                "/_profile/acme/favorites",
                "/_profile/nope/favorites",
                StatusCode::NOT_FOUND,
            ),
            ("/_avatar/acme", "/_avatar/nope", StatusCode::NOT_FOUND),
        ] {
            let (hidden_name, unknown_name) = if unknown == "/_group/acme/nope" {
                ("team", "nope")
            } else {
                ("acme", "nope")
            };
            let a = Session::get_as(&gq.app, hidden, session).await;
            let b = Session::get_as(&gq.app, unknown, session).await;
            assert_eq!(a.status, status, "{hidden}: {}", a.body);
            assert_eq!(a.status, b.status, "{hidden}");
            assert_eq!(without_length(&a), without_length(&b), "{hidden}");
            assert_eq!(
                without_name(&a, hidden_name),
                without_name(&b, unknown_name),
                "{hidden}"
            );
        }
    }
}

/// The management form names a group too, in every action a non-admin has.
#[tokio::test]
async fn managing_a_group_the_viewer_is_not_in_answers_exactly_like_an_unknown_name() {
    let gq = Instance::new().await;
    let alice = gq.user("alice").await;
    gq.user("carol").await;
    gq.group("acme", &alice, None).await;

    let carol = Session::login(&gq.app, "carol").await;
    for (action, field) in [
        ("set_description", "name"),
        ("set_member", "name"),
        ("remove_member", "name"),
        ("delete_group", "name"),
        ("set_storage_quota", "name"),
        ("add_group", "parent"),
    ] {
        let fields = |name| [("group_action", action), (field, name)];
        let hidden = carol.post(&gq.app, "/_groups", &fields("acme")).await;
        let unknown = carol.post(&gq.app, "/_groups", &fields("nope")).await;
        assert_eq!(hidden.status, StatusCode::FORBIDDEN, "{action}: {}", hidden.body);
        assert_eq!(hidden.status, unknown.status, "{action}");
        assert_eq!(hidden.headers, unknown.headers, "{action}");
        assert_eq!(
            without_name(&hidden, "acme"),
            without_name(&unknown, "nope"),
            "{action}"
        );
    }
}

/// Membership at any tier opens the page with its members and every repo,
/// unlisted and private ones included, and a global admin needs none.
#[tokio::test]
async fn shows_members_and_every_repo_to_a_member_and_an_admin() {
    let gq = Instance::new().await;
    let alice = gq.user("alice").await;
    gq.user("bob").await;
    gitquarry_test_support::user(&gq.ctx, "root", true).await;
    let acme = gq.group("acme", &alice, None).await;
    gq.add_member("acme", "bob", "guest").await;
    gq.repo("acme/secret", &acme, Visibility::Private).await;
    gq.repo("acme/hidden", &acme, Visibility::Unlisted).await;

    for username in ["bob", "root"] {
        let session = gq.login(username).await;
        let page = gq.get("/_group/acme", Some(&session)).await;
        for href in ["/_profile/alice", "/acme/secret", "/acme/hidden"] {
            assert!(
                main_of(&page).contains(&format!(r#"href="{href}""#)),
                "{href} missing for {username}: {}",
                page.body
            );
        }
        let profile = Session::get_as(&gq.app, "/_profile/acme", Some(&session)).await;
        assert_eq!(profile.status, StatusCode::SEE_OTHER);
        assert_eq!(profile.location(), "/_group/acme");
    }
}

/// A subgroup's page has to show the members it inherited — that inheritance
/// is what subgroups are for — but mark them, or the page reads as though
/// this group granted access it never did.
#[tokio::test]
async fn marks_a_member_whose_role_comes_from_a_parent() {
    let gq = Instance::new().await;
    let alice = gq.user("alice").await;
    let bob = gq.user("bob").await;
    let acme = gq.group("acme", &alice, None).await;
    gq.group("team", &bob, Some(&acme)).await;

    let session = gq.login("bob").await;
    let page = gq.get("/_group/acme/team", Some(&session)).await;
    assert!(main_of(&page).contains(r#"href="/_profile/alice""#), "{}", page.body);
    assert!(main_of(&page).contains(r#"href="/_profile/bob""#), "{}", page.body);
    assert_eq!(main_of(&page).matches("(inherited)").count(), 1, "{}", page.body);
}

/// The breadcrumb is the only way back up from a subgroup page.
#[tokio::test]
async fn links_every_ancestor_in_the_breadcrumb() {
    let gq = Instance::new().await;
    let alice = gq.user("alice").await;
    let acme = gq.group("acme", &alice, None).await;
    gq.group("team", &alice, Some(&acme)).await;

    let session = gq.login("alice").await;
    let page = gq.get("/_group/acme/team", Some(&session)).await;
    assert!(main_of(&page).contains(r#"href="/_group/acme""#), "{}", page.body);
    // The page's own group is the last crumb, not a link to itself.
    assert!(!main_of(&page).contains(r#"href="/_group/acme/team""#), "{}", page.body);
}

/// Membership inherits downward only: the parent's page is a 404 for a member
/// of just the subgroup, so its crumb can't be a link.
#[tokio::test]
async fn a_member_of_only_a_subgroup_does_not_see_its_parent() {
    let gq = Instance::new().await;
    let alice = gq.user("alice").await;
    gq.user("bob").await;
    let acme = gq.group("acme", &alice, None).await;
    gq.group("team", &alice, Some(&acme)).await;
    gq.add_member("acme/team", "bob", "developer").await;

    let session = gq.login("bob").await;
    let page = gq.get("/_group/acme/team", Some(&session)).await;
    assert!(!main_of(&page).contains(r#"href="/_group/acme""#), "{}", page.body);
    let parent = Session::get_as(&gq.app, "/_group/acme", Some(&session)).await;
    assert_eq!(parent.status, StatusCode::NOT_FOUND, "{}", parent.body);
}

#[tokio::test]
async fn offers_a_manage_link_only_to_someone_who_may_manage() {
    let gq = Instance::new().await;
    let alice = gq.user("alice").await;
    gq.user("bob").await;
    gq.group("acme", &alice, None).await;
    gq.add_member("acme", "bob", "developer").await;

    let bob = gq.login("bob").await;
    let plain = gq.get("/_group/acme", Some(&bob)).await;
    assert!(!main_of(&plain).contains("manage this group"), "{}", plain.body);

    let alice = gq.login("alice").await;
    let owner = gq.get("/_group/acme", Some(&alice)).await;
    assert!(main_of(&owner).contains(r#"href="/_groups""#), "{}", owner.body);
    assert!(main_of(&owner).contains("manage this group"), "{}", owner.body);
}

/// A group's name heads its repos' pages for everyone, but only a member may
/// open the group, so nobody else is offered a link to it.
#[tokio::test]
async fn a_repo_header_links_its_group_only_for_someone_who_can_open_it() {
    let gq = Instance::new().await;
    let alice = gq.user("alice").await;
    gq.user("mallory").await;
    let acme = gq.group("acme", &alice, None).await;
    let team = gq.group("team", &alice, Some(&acme)).await;
    gq.repo("acme/open", &acme, Visibility::Public).await;
    gq.repo("acme/team/open", &team, Visibility::Public).await;

    let member = gq.login("alice").await;
    let outsider = gq.login("mallory").await;
    for (path, group, href) in [
        ("/acme/open", "acme", "/_profile/acme"),
        ("/acme%2Fteam%2Fopen", "acme/team", "/_group/acme/team"),
    ] {
        let link = format!(r#"<a href="{href}">{group}</a>"#);
        let page = gq.get(path, Some(&member)).await;
        assert!(main_of(&page).contains(&link), "{path}: {}", page.body);
        for session in [None, Some(outsider.as_str())] {
            let page = gq.get(path, session).await;
            assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
            let heading = main_of(&page).split("</h1>").next().unwrap();
            assert!(heading.contains(&format!("{group} / ")), "{path}: {}", page.body);
            assert!(!heading.contains("<a "), "{path}: {}", page.body);
        }
    }
}
