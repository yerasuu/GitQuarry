//! What the pages and forms that take a repo's or a group's name say of one the viewer can't
//! see, and what the server reads to do so, against the same for a name nobody has.

use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::Group;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_test_support::counted::{Counted, damage};
use gitquarry_test_support::namespaces::{group_of, lose_group, move_repo, owned_repo};
use gitquarry_test_support::{Session, account, ctx, user};
use s3db::Entity;
use std::sync::Arc;

/// Names under `other` that stand for a repo in some way, all private.
const HIDDEN: [&str; 6] = [
    "repo-concealed",
    "repo-deleted",
    "repo-damaged",
    "repo-moved",
    "repo-ruined",
    "repo-orphaned",
];
const NEVER: &str = "nonexistent";

struct World {
    dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    eve: Session,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(&dir.path().join("source")));
    let alice = account(&ctx, "alice", None).await.uid;
    user(&ctx, "eve", false).await;
    let other = group_of(&ctx, &alice, "other", None).await;
    let deep = group_of(&ctx, &alice, "deep", Some(&other)).await;
    owned_repo(&ctx, "other/repo-concealed").await;
    let deleted = owned_repo(&ctx, "other/repo-deleted").await;
    repo::delete(&ctx, &deleted, "other/repo-deleted").await.unwrap();
    let damaged = owned_repo(&ctx, "other/repo-damaged").await;
    damage(&ctx, &RepoConfig::COLLECTION.key(damaged.uid.as_str()).unwrap()).await;
    let moved = owned_repo(&ctx, "other/repo-moved").await;
    move_repo(&ctx, &moved, "other/repo-moved", "other/deep/now").await;
    let ruined = owned_repo(&ctx, "other/repo-ruined").await;
    group_of(&ctx, &alice, "damaged", Some(&deep)).await;
    move_repo(&ctx, &ruined, "other/repo-ruined", "other/deep/damaged/now").await;
    damage_group(&ctx, "other/deep/damaged").await;
    let orphaned = owned_repo(&ctx, "other/repo-orphaned").await;
    let gone = group_of(&ctx, &alice, "gone", None).await;
    group_of(&ctx, &alice, "inner", Some(&gone)).await;
    move_repo(&ctx, &orphaned, "other/repo-orphaned", "gone/inner/now").await;
    for group in ["gone/inner", "gone"] {
        lose_group(&ctx, group).await;
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let eve = Session::login(&app, "eve").await;
    World { dir, ctx, eve }
}

async fn damage_group(ctx: &AppContext, name: &str) {
    damage(ctx, &Group::COLLECTION.key(name).unwrap()).await;
}

enum Ask<'a> {
    Get(&'a str, Option<&'a Session>),
    Post(&'a str, &'a [(&'a str, &'a str)], &'a Session),
}

type Answer = (StatusCode, (usize, usize), String, String);

/// What `ask`, with `name` for each `NAME` in it, is answered by a server that has read
/// nothing yet, and once more after that.
async fn answers(world: &World, ask: &Ask<'_>, name: &str) -> [Answer; 2] {
    let dir = tempfile::tempdir_in(world.dir.path()).unwrap();
    let counted = Counted::over(&world.ctx, dir.path()).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&counted.ctx));
    let once = async || {
        counted.reset();
        let page = match ask {
            Ask::Get(path, session) => {
                let cookie = session.map(|session| session.cookie.as_str());
                Session::get_as(&app, &path.replace("NAME", name), cookie).await
            }
            Ask::Post(path, fields, session) => {
                let fields: Vec<_> = fields
                    .iter()
                    .map(|(key, value)| (*key, value.replace("NAME", name)))
                    .collect();
                let fields: Vec<_> = fields.iter().map(|(key, value)| (*key, value.as_str())).collect();
                session.post(&app, &path.replace("NAME", name), &fields).await
            }
        };
        let reads = counted.reads().await;
        let location = page.location().replace(name, "NAME");
        (page.status, reads, location, page.body.replace(name, "NAME"))
    };
    [once().await, once().await]
}

#[tokio::test]
async fn a_page_of_a_hidden_repo_costs_what_one_of_no_repo_does() {
    let world = world().await;
    for path in [
        "/other/NAME",
        "/other/NAME?view=settings",
        "/other/NAME?view=log",
        "/other/NAME/blob/main/f.txt",
        "/_raw/plain/other/NAME?path=f.txt",
        "/_raw/plain/other/NAME/refs/heads/main/f.txt",
        "/_raw/atom/other/NAME",
    ] {
        for (who, session) in [("nobody", None), ("eve", Some(&world.eve))] {
            let ask = Ask::Get(path, session);
            let missing = answers(&world, &ask, NEVER).await;
            assert_eq!(missing[0].0, StatusCode::NOT_FOUND, "{path}, {who}");
            for name in HIDDEN {
                assert_eq!(answers(&world, &ask, name).await, missing, "{path}, {who}, {name}");
            }
        }
    }
}

#[tokio::test]
async fn a_damaged_group_tells_no_hidden_repo_in_it_from_a_missing_one() {
    let world = world().await;
    damage_group(&world.ctx, "other").await;
    for path in ["/other/NAME", "/_raw/plain/other/NAME?path=f.txt"] {
        for session in [None, Some(&world.eve)] {
            let ask = Ask::Get(path, session);
            let missing = answers(&world, &ask, NEVER).await;
            for name in HIDDEN {
                assert_eq!(answers(&world, &ask, name).await, missing, "{path}, {name}");
            }
        }
    }
}

#[tokio::test]
async fn a_form_about_a_hidden_repo_costs_what_one_about_no_repo_does() {
    let world = world().await;
    let forms: [(&str, &[(&str, &str)]); 6] = [
        ("/_watch/other/NAME", &[]),
        ("/_branches/delete/other/NAME", &[("branch", "main")]),
        ("/_tags/create/other/NAME", &[("tag", "v1"), ("source", "main")]),
        ("/_fork/other/NAME", &[("namespace", "eve"), ("name", "copy")]),
        (
            "/_account/favorites",
            &[("star_action", "toggle_star"), ("repo", "other/NAME")],
        ),
        ("/other/NAME", &[("action", "set_description")]),
    ];
    for (path, fields) in forms {
        let ask = Ask::Post(path, fields, &world.eve);
        let missing = answers(&world, &ask, NEVER).await;
        for name in HIDDEN {
            assert_eq!(answers(&world, &ask, name).await, missing, "{path}, {name}");
        }
        assert_eq!(missing[0].0, StatusCode::NOT_FOUND, "{path}: {}", missing[0].3);
    }
}

#[tokio::test]
async fn a_hidden_group_costs_what_no_group_does() {
    let world = world().await;
    let alice = account(&world.ctx, "olga", None).await.uid;
    group_of(&world.ctx, &alice, "undisclosed", None).await;
    for path in ["/_group/NAME", "/_profile/NAME"] {
        for (who, session) in [("nobody", None), ("eve", Some(&world.eve))] {
            let ask = Ask::Get(path, session);
            let mut missing = answers(&world, &ask, NEVER).await;
            let mut hidden = answers(&world, &ask, "undisclosed").await;
            // A profile draws an avatar out of the name, whoever has it.
            if path.starts_with("/_profile") {
                for (.., body) in missing.iter_mut().chain(&mut hidden) {
                    body.clear();
                }
            }
            assert_eq!(hidden, missing, "{path}, {who}");
        }
    }
    let ask = Ask::Post(
        "/_groups",
        &[
            ("group_action", "set_description"),
            ("name", "NAME"),
            ("description", "mine"),
        ],
        &world.eve,
    );
    let missing = answers(&world, &ask, NEVER).await;
    assert_eq!(answers(&world, &ask, "undisclosed").await, missing);
}
