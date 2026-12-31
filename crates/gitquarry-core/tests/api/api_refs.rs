//! `/_api/v1/repos/{uid}/{branches,tags}` as a client sees them, through
//! `api::router`: what creating and deleting a ref leaves behind, who may, and
//! everything that refuses a push refusing them too.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::idempotency;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime, Selection};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::domain::{release, repo};
use gitquarry_core::events::RepoEvent;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::counted::Counted;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::namespaces::group_of;
use gitquarry_test_support::{Page, Work, account, ctx, git, send};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, mpsc};
use std::time::Duration;

const REFS: &[(Subject, Level)] = &[(Subject::Contents, Level::Read), (Subject::Refs, Level::Write)];

struct World {
    dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    proj: Arc<ResolvedRepo>,
    first: String,
    main: String,
    /// The tag object of the annotated `v2`.
    annotated: String,
}

/// Private `alice/proj`, with `bob` a developer and `carol` a reporter: the
/// branches `main` (the default one), `topic` and `team/a` and the tags `v1`,
/// `kept` and `v2`, all at the second commit but `topic` and `v1`, at the first.
/// `release` and `stable` are a protected branch and tag, both there.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let alice = account(&ctx, "alice", None).await;
    for name in ["bob", "carol"] {
        account(&ctx, name, None).await;
    }
    let owner = Some(OwnerRef::User(alice.uid));
    let proj = repo::create(&ctx, "alice/proj", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    for (user, permission) in [("bob", Permission::Developer), ("carol", Permission::Reporter)] {
        let _ = repo::set_permission(&ctx, &proj.uid, user, Some(permission), Locale::En)
            .await
            .unwrap();
    }
    let work = Work::new().await;
    let first = work.commit(&[("src/a.txt", "one\n")], "first").await;
    git(work.path(), &["branch", "topic"]).await;
    git(work.path(), &["tag", "v1"]).await;
    let main = work.commit(&[("b.txt", "two\n")], "second").await;
    for branch in ["team/a", "release"] {
        git(work.path(), &["branch", branch]).await;
    }
    for tag in ["kept", "stable"] {
        git(work.path(), &["tag", tag]).await;
    }
    git(work.path(), &["tag", "-a", "-m", "two", "v2"]).await;
    let annotated = git(work.path(), &["rev-parse", "refs/tags/v2"])
        .await
        .trim()
        .to_string();
    work.push(&proj, "refs/heads/main").await;
    change(&ctx, &proj, |config| {
        config.protected_branches = ["release".to_string(), "hotfix".to_string()].into();
        config.protected_tags = ["stable".to_string(), "lts".to_string()].into();
    })
    .await;
    World {
        dir,
        ctx,
        proj: Arc::new(proj),
        first,
        main,
        annotated,
    }
}

async fn change(ctx: &AppContext, repo: &ResolvedRepo, edit: impl FnOnce(&mut RepoConfig)) {
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    edit(&mut config);
    let backend = ctx.backend();
    let _ = settings::put_repo_config(
        backend.as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
}

/// A bearer of `username`'s with `held` on `repo`, confined to `paths` there
/// unless that is empty.
async fn bearer(
    ctx: &AppContext,
    username: &str,
    repo: &Uid,
    ceiling: Permission,
    held: &[(Subject, Level)],
    paths: &[&str],
) -> String {
    let (user, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    let mut grant = ApiGrant {
        permissions: held.iter().copied().collect(),
        ..ApiGrant::default()
    };
    if !paths.is_empty() {
        let paths = paths.iter().map(ToString::to_string).collect::<BTreeSet<_>>();
        grant.paths.insert(repo.clone(), paths);
    }
    let repos = BTreeMap::from([(repo.clone(), ceiling)]);
    let made = pat::create_api(ctx, &user.unwrap().uid, "agent", repos, grant, Lifetime::Default).await;
    format!("Bearer {}", made.unwrap().unwrap().1)
}

async fn call(ctx: &Arc<AppContext>, method: Method, uri: &str, bearer: &str, body: &Value, key: Option<&str>) -> Page {
    let app = axum::Router::new().merge(api::router(ctx)).with_state(Arc::clone(ctx));
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/_api/v1/repos/{uri}"))
        .header(header::HOST, "gq.example")
        .header(header::AUTHORIZATION, bearer);
    if let Some(key) = key {
        request = request.header(idempotency::HEADER, key);
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    send(&app, request.body(body).unwrap()).await
}

impl World {
    async fn token(&self, username: &str) -> String {
        bearer(&self.ctx, username, &self.proj.uid, Permission::Owner, REFS, &[]).await
    }

    async fn create(&self, bearer: &str, kind: &str, name: &str, target: &str) -> Page {
        let body = json!({ "name": name, "target": target });
        call(
            &self.ctx,
            Method::POST,
            &format!("{}/{kind}", self.proj.uid),
            bearer,
            &body,
            None,
        )
        .await
    }

    async fn delete(&self, bearer: &str, path: &str, body: Value) -> Page {
        call(
            &self.ctx,
            Method::DELETE,
            &format!("{}/{path}", self.proj.uid),
            bearer,
            &body,
            None,
        )
        .await
    }

    async fn refs(&self) -> BTreeMap<String, String> {
        self.proj.remote.get_latest_manifest().await.unwrap().0.refs
    }

    fn pushes(&self) -> mpsc::Receiver<RepoEvent> {
        let (tx, rx) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        self.ctx.events.register(Arc::new(move |event| {
            let _ = tx.lock().unwrap().send(event);
        }));
        rx
    }
}

fn parsed(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|e| panic!("{e}: {}", page.body))
}

#[track_caller]
fn assert_error(page: &Page, status: StatusCode, code: &str, what: &str) {
    assert_eq!(page.status, status, "{what}: {}", page.body);
    assert_eq!(parsed(page)["code"], code, "{what}: {}", page.body);
}

async fn next_push(events: &mpsc::Receiver<RepoEvent>) -> (String, Option<String>, Option<String>, Option<String>) {
    let event = tokio::task::block_in_place(|| events.recv_timeout(Duration::from_secs(10))).expect("no push event");
    let RepoEvent::Push { mut refs, pusher, .. } = event else {
        panic!("not a push event: {event:?}");
    };
    assert_eq!(refs.len(), 1);
    let moved = refs.remove(0);
    (moved.refname, moved.old, moved.new, pusher)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_developer_creates_and_deletes_branches_and_tags() {
    let w = world().await;
    let bob = w.token("bob").await;
    let events = w.pushes();
    for (kind, noun, prefix) in [("branches", "branch", "refs/heads/"), ("tags", "tag", "refs/tags/")] {
        // By a branch, a tag, an annotated tag, a sha and an ancestor.
        for (target, sha) in [
            ("topic", &w.first),
            ("v1", &w.first),
            ("v2", &w.main),
            (w.first.as_str(), &w.first),
            ("main~1", &w.first),
        ] {
            let refname = format!("{prefix}new/one");
            let page = w.create(&bob, kind, "new/one", target).await;
            assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
            let answer = parsed(&page);
            assert_eq!(
                (&answer["name"], &answer["uid"]),
                (&json!("new/one"), &json!("new/one"))
            );
            assert_eq!((&answer["ref"], &answer["sha"]), (&json!(refname), &json!(sha)));
            assert_eq!(answer["permission"], "developer");
            assert_eq!(w.refs().await.get(&refname), Some(sha));
            let pusher = Some("bob".to_string());
            let created = (refname.clone(), None, Some(sha.clone()), pusher.clone());
            assert_eq!(next_push(&events).await, created);

            // What it answers is where its commits are read.
            let listed = page.location().strip_prefix("/_api/v1/repos/").unwrap().to_string();
            let listed = call(&w.ctx, Method::GET, &listed, &bob, &Value::Null, None).await;
            assert_eq!(parsed(&listed)["revision"], **sha, "{}", listed.body);

            let page = w.delete(&bob, &format!("{kind}/new%2Fone"), Value::Null).await;
            assert_eq!(page.status, StatusCode::OK, "{}", page.body);
            assert_eq!(parsed(&page)["sha"], **sha);
            assert!(!w.refs().await.contains_key(&refname));
            assert_eq!(next_push(&events).await, (refname, Some(sha.clone()), None, pusher));
        }
        let trail = Request::get(format!("/_api/v1/tokens/self/audit?limit=2&action={noun}.delete"));
        let app = axum::Router::new()
            .merge(api::router(&w.ctx))
            .with_state(Arc::clone(&w.ctx));
        let page = send(
            &app,
            trail.header(header::AUTHORIZATION, &bob).body(Body::empty()).unwrap(),
        )
        .await;
        let trail = parsed(&page);
        assert_eq!(trail["items"][0]["action"], format!("{noun}.delete"), "{trail}");
        assert_eq!(trail["items"][0]["repo"], "alice/proj", "{trail}");
    }
}

#[tokio::test]
async fn only_a_developer_with_refs_write_over_the_whole_repo_may() {
    let w = world().await;
    let uid = &w.proj.uid;
    let before = w.refs().await;
    let every_scope = {
        let grant = ApiGrant {
            scopes: [ApiScope::RepoAdmin, ApiScope::RepoMerge].into(),
            ..ApiGrant::default()
        };
        grant.translated().permissions.clone().into_iter().collect::<Vec<_>>()
    };
    let everything: Vec<_> = every_scope
        .iter()
        .copied()
        .filter(|(subject, _)| *subject != Subject::RepoCreate)
        .collect();
    let refs_alone = &[(Subject::Refs, Level::Write)];
    for (what, bearer, status) in [
        (
            "without refs:write",
            bearer(&w.ctx, "bob", uid, Permission::Owner, &everything, &[]).await,
            StatusCode::FORBIDDEN,
        ),
        ("a reporter's", w.token("carol").await, StatusCode::FORBIDDEN),
        (
            "a low ceiling",
            bearer(&w.ctx, "bob", uid, Permission::Reporter, REFS, &[]).await,
            StatusCode::FORBIDDEN,
        ),
        (
            "confined to a path",
            bearer(&w.ctx, "bob", uid, Permission::Owner, REFS, &["src"]).await,
            StatusCode::FORBIDDEN,
        ),
        (
            "refs alone, confined",
            bearer(&w.ctx, "bob", uid, Permission::Owner, refs_alone, &["src"]).await,
            StatusCode::FORBIDDEN,
        ),
        (
            "neither",
            bearer(
                &w.ctx,
                "bob",
                uid,
                Permission::Owner,
                &[(Subject::Issues, Level::Write)],
                &[],
            )
            .await,
            StatusCode::NOT_FOUND,
        ),
    ] {
        for kind in ["branches", "tags"] {
            assert_eq!(w.create(&bearer, kind, "new", "main").await.status, status, "{what}");
        }
        for path in ["branches/topic", "tags/v1", "branches/none", "tags/none"] {
            assert_eq!(
                w.delete(&bearer, path, Value::Null).await.status,
                status,
                "{what} {path}"
            );
        }
    }
    assert_eq!(w.refs().await, before);

    let alone = bearer(&w.ctx, "bob", uid, Permission::Developer, refs_alone, &[]).await;
    let page = w.create(&alone, "branches", "new", "main").await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}

#[tokio::test]
async fn what_a_push_refuses_is_refused() {
    let w = world().await;
    let (alice, bob) = (w.token("alice").await, w.token("bob").await);
    let _ = release::create(&w.ctx, &w.proj, "kept", "Kept", "", false, false, "alice", Locale::En)
        .await
        .unwrap();
    let before = w.refs().await;
    // Not even by the repo's owner.
    for bearer in [&alice, &bob] {
        for (path, why) in [
            ("branches/main", "HEAD points to"),
            ("branches/release", "protected branch"),
            ("tags/stable", "protected tag"),
            ("tags/kept", "has a release"),
        ] {
            for query in ["", "?dry_run=true"] {
                let page = w.delete(bearer, &format!("{path}{query}"), Value::Null).await;
                assert_error(&page, StatusCode::FORBIDDEN, "forbidden", path);
                assert!(page.body.contains(why), "{path}: {}", page.body);
                assert!(!page.body.contains("push rejected"), "{path}: {}", page.body);
            }
        }
    }
    // A protected name that is free is for whoever may push to it.
    for (kind, name) in [("branches", "hotfix"), ("tags", "lts")] {
        let page = w.create(&bob, &format!("{kind}?dry_run=true"), name, "main").await;
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", name);
        let page = w.create(&bob, kind, name, "main").await;
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", name);
    }
    assert_eq!(w.refs().await, before);
    for (kind, name) in [("branches", "hotfix"), ("tags", "lts")] {
        let page = w.create(&alice, kind, name, "main").await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    }

    let before = w.refs().await;
    change(&w.ctx, &w.proj, |config| config.archived = true).await;
    for page in [
        w.create(&alice, "branches", "new", "main").await,
        w.create(&alice, "tags", "new", "main").await,
        w.delete(&alice, "branches/topic", Value::Null).await,
        w.delete(&alice, "tags/v1", Value::Null).await,
    ] {
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "archived");
        assert!(page.body.contains("archived"), "{}", page.body);
    }
    assert_eq!(w.refs().await, before);
}

#[tokio::test]
async fn names_and_targets_are_checked_before_git_or_the_bucket_see_them() {
    let w = world().await;
    let bob = w.token("bob").await;
    let before = w.refs().await;
    let bad = StatusCode::BAD_REQUEST;
    for kind in ["branches", "tags"] {
        for name in [
            "", " ", "-D", "--all", "a..b", "../x", "/x", "x/", "a//b", ".hidden", "a/.b", "x.lock", "x.", "a b",
            "a\nb", "a\0b", "a:b", "a*", "a^", "a~1", "@{u}", "é", "a\\b",
        ] {
            let page = w.create(&bob, kind, name, "main").await;
            assert_error(&page, bad, "invalid_parameter", &format!("{kind} {name:?}"));
        }
        for path in ["-D", "a%20b", "..%2Fx", "a%2F", "x.lock", "a%00b"] {
            let page = w.delete(&bob, &format!("{kind}/{path}"), Value::Null).await;
            assert_error(&page, bad, "invalid_parameter", &format!("{kind} {path:?}"));
        }
        // Not UTF-8: no segment of the path is read, the uid neither.
        let page = w.delete(&bob, &format!("{kind}/%FF"), Value::Null).await;
        assert_error(&page, StatusCode::NOT_FOUND, "not_found", "%FF");
        for target in ["", "--all", "main..topic", "a b", ":/first"] {
            let page = w.create(&bob, kind, "new", target).await;
            assert_error(&page, bad, "invalid_parameter", &format!("target {target:?}"));
        }
        for target in ["nowhere", &"1".repeat(40), "main^{tree}"] {
            let page = w.create(&bob, kind, "new", target).await;
            assert_error(&page, StatusCode::NOT_FOUND, "not_found", target);
        }
        let page = w.delete(&bob, &format!("{kind}/none"), Value::Null).await;
        assert_error(&page, StatusCode::NOT_FOUND, "not_found", "none");
        let page = w.delete(&bob, &format!("{kind}/none"), json!({ "force": true })).await;
        assert_error(&page, bad, "invalid_parameter", "an unknown field");
    }
    let page = w.create(&bob, "branches", "HEAD", "main").await;
    assert_error(&page, bad, "invalid_parameter", "HEAD");
    for (kind, name) in [("branches", "topic"), ("tags", "v1")] {
        let page = w.create(&bob, kind, name, "main").await;
        assert_error(&page, StatusCode::CONFLICT, "already_exists", name);
    }
    for (kind, name) in [("branches", "team"), ("branches", "topic/a"), ("tags", "v1/rc1")] {
        let page = w.create(&bob, kind, name, "main").await;
        assert_error(&page, bad, "invalid_parameter", name);
    }
    assert_eq!(w.refs().await, before);
}

#[tokio::test]
async fn a_delete_that_names_a_sha_goes_ahead_only_there() {
    let w = world().await;
    let bob = w.token("bob").await;
    for (path, refname, sha) in [
        ("branches/topic", "refs/heads/topic", &w.first),
        ("tags/v2", "refs/tags/v2", &w.annotated),
    ] {
        let page = w.delete(&bob, path, json!({ "sha": w.main })).await;
        assert_error(&page, StatusCode::CONFLICT, "stale_head", path);
        let page = w.delete(&bob, path, json!({ "sha": "main" })).await;
        assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", path);
        assert_eq!(w.refs().await.get(refname), Some(sha));
        let page = w.delete(&bob, path, json!({ "sha": sha.to_uppercase() })).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(!w.refs().await.contains_key(refname));
    }
}

#[tokio::test]
async fn a_dry_run_changes_nothing_and_a_replay_runs_once() {
    let w = world().await;
    let bob = w.token("bob").await;
    let events = w.pushes();
    let before = w.refs().await;
    let page = w.create(&bob, "branches?dry_run=true", "new", "main").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let answer = parsed(&page);
    assert_eq!((&answer["uid"], &answer["url"]), (&Value::Null, &Value::Null));
    assert_eq!(answer["sha"], w.main);
    let page = w.delete(&bob, "tags/v1?dry_run=true", Value::Null).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(w.refs().await, before);

    let uri = format!("{}/tags", w.proj.uid);
    let body = json!({ "name": "new", "target": "main" });
    let first = call(&w.ctx, Method::POST, &uri, &bob, &body, Some("once")).await;
    let again = call(&w.ctx, Method::POST, &uri, &bob, &body, Some("once")).await;
    assert_eq!((first.status, again.status), (StatusCode::CREATED, StatusCode::CREATED));
    assert_eq!(first.body, again.body);
    let pushed = tokio::task::spawn_blocking(move || {
        let first = events.recv_timeout(Duration::from_secs(10)).is_ok();
        (first, events.recv_timeout(Duration::from_millis(300)).is_ok())
    });
    assert_eq!(pushed.await.unwrap(), (true, false));
}

/// Whoever holds the token may be the owner: it is as far as the token goes that
/// decides, for an instance admin's too.
#[tokio::test]
async fn a_token_below_owner_does_not_create_a_protected_name() {
    let w = world().await;
    let (mut root, etag) = {
        account(&w.ctx, "root", None).await;
        access::get_user(w.ctx.backend().as_ref(), &w.ctx.cipher, "root")
            .await
            .unwrap()
    };
    root.as_mut().unwrap().is_admin = true;
    let _ = access::put_user(w.ctx.backend().as_ref(), &w.ctx.cipher, &root.unwrap(), etag.as_deref())
        .await
        .unwrap();
    // Being an admin opens no repo to a token by itself.
    let _ = repo::set_permission(&w.ctx, &w.proj.uid, "root", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let before = w.refs().await;
    for owner in ["alice", "root"] {
        for ceiling in [Permission::Developer, Permission::Maintainer] {
            let capped = bearer(&w.ctx, owner, &w.proj.uid, ceiling, REFS, &[]).await;
            for (kind, name) in [("branches", "hotfix"), ("tags", "lts")] {
                for query in ["?dry_run=true", ""] {
                    let what = format!("{owner} {ceiling:?} {kind}{query}");
                    let page = w.create(&capped, &format!("{kind}{query}"), name, "main").await;
                    assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &what);
                    assert!(
                        page.body.contains("this token's ceiling is lower"),
                        "{what}: {}",
                        page.body
                    );
                }
            }
        }
    }
    assert_eq!(w.refs().await, before);

    let capped = bearer(&w.ctx, "alice", &w.proj.uid, Permission::Developer, REFS, &[]).await;
    let page = w.create(&capped, "branches", "free", "main").await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}

/// Another process moves the branch, protects it, archives the repo or takes the
/// caller's access right before the refs are stored.
#[tokio::test]
async fn a_change_that_lands_first_wins() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Change {
        Moved,
        Unrelated,
        Protected,
        Archived,
        Grant,
    }
    for change_first in [
        Change::Moved,
        Change::Unrelated,
        Change::Protected,
        Change::Archived,
        Change::Grant,
    ] {
        let w = world().await;
        let bob = w.token("bob").await;
        let (elsewhere, proj, main) = (Arc::clone(&w.ctx), Arc::clone(&w.proj), w.main.clone());
        let racing = Arc::new(Interrupted::new(
            w.ctx.backend(),
            Before::Put,
            format!("repos/{}/refs.json", w.proj.uid),
            async move {
                let point = async |name: &str| {
                    let (mut manifest, etag) = proj.remote.get_latest_manifest().await.unwrap();
                    manifest.refs.insert(name.to_string(), main.clone());
                    let _ = proj.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
                };
                match change_first {
                    Change::Moved => point("refs/heads/topic").await,
                    Change::Unrelated => point("refs/heads/other").await,
                    Change::Protected => {
                        change(&elsewhere, &proj, |config| {
                            config.protected_branches.insert("topic".to_string());
                        })
                        .await;
                        point("refs/heads/other").await;
                    }
                    Change::Archived => {
                        change(&elsewhere, &proj, |config| config.archived = true).await;
                        point("refs/heads/other").await;
                    }
                    Change::Grant => {
                        let _ = repo::set_permission(&elsewhere, &proj.uid, "bob", None, Locale::En)
                            .await
                            .unwrap();
                        point("refs/heads/other").await;
                    }
                }
            },
        ));
        let server = Arc::new(AppContext {
            backend: Arc::clone(&racing) as Arc<dyn Backend>,
            cipher: Arc::clone(&w.ctx.cipher),
            ..ctx(&w.dir.path().join("server"))
        });
        let uri = format!("{}/branches/topic", w.proj.uid);
        let page = call(&server, Method::DELETE, &uri, &bob, &Value::Null, None).await;
        assert!(racing.happened().await, "{change_first:?}");
        let expected = match change_first {
            Change::Moved => StatusCode::CONFLICT,
            Change::Unrelated => StatusCode::OK,
            Change::Protected | Change::Archived => StatusCode::FORBIDDEN,
            Change::Grant => StatusCode::NOT_FOUND,
        };
        assert_eq!(page.status, expected, "{change_first:?}: {}", page.body);
        let refs = w.refs().await;
        let gone = !refs.contains_key("refs/heads/topic");
        assert_eq!(gone, change_first == Change::Unrelated, "{change_first:?}");
        // What the other one wrote is still there.
        assert_eq!(
            refs.contains_key("refs/heads/other"),
            change_first != Change::Moved,
            "{change_first:?}"
        );
    }
}

/// Somebody else's repo answers as one that never was, for the same reads.
#[tokio::test]
async fn a_hidden_repo_answers_and_costs_what_a_missing_one_does() {
    let w = world().await;
    let dave = account(&w.ctx, "dave", None).await.uid;
    let own = group_of(&w.ctx, &dave, "own", None).await;
    let selection = Selection {
        repos: BTreeMap::new(),
        namespaces: [(own.uid, Permission::Developer)].into(),
    };
    let grant = ApiGrant {
        permissions: REFS.iter().copied().collect(),
        ..ApiGrant::default()
    };
    let made = pat::create_over(&w.ctx, &dave, "agent", selection, Some(grant), Lifetime::Default).await;
    let bearer = format!("Bearer {}", made.unwrap().unwrap().1);
    // Its first use is written down, which is no part of the comparison.
    w.delete(&bearer, "tags/v1", Value::Null).await;
    let new = json!({ "name": "new", "target": "main" });
    for (method, path, body) in [
        (Method::POST, "branches", &new),
        (Method::POST, "tags", &new),
        (Method::DELETE, "branches/topic", &Value::Null),
        (Method::DELETE, "tags/v1", &Value::Null),
    ] {
        let mut answers = Vec::new();
        for uid in [&w.proj.uid, &Uid::new()] {
            let dir = tempfile::tempdir().unwrap();
            let counted = Counted::over(&w.ctx, dir.path()).await;
            counted.reset();
            let page = call(
                &counted.ctx,
                method.clone(),
                &format!("{uid}/{path}"),
                &bearer,
                body,
                None,
            )
            .await;
            assert_error(&page, StatusCode::NOT_FOUND, "not_found", path);
            answers.push((page.body, counted.reads().await));
        }
        assert_eq!(answers[0], answers[1], "{path}");
    }
}
