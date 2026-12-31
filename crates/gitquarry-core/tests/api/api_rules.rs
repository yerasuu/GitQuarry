//! `/_api/v1/repos/{uid}/rules` and `.../default-branch` as a client sees them,
//! through `api::router`: what a change leaves stored and audited, who may, and
//! what is refused with nothing written.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Edit, EditOutcome, Lifetime, Selection, Widening};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Group, Permission};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, audit, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::counted::Counted;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::namespaces::{group_of, owned_repo, set_role};
use gitquarry_test_support::{Page, account, ctx, send, set_admin};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const RULES: &[(Subject, Level)] = &[(Subject::Contents, Level::Read), (Subject::Rules, Level::Write)];

struct World {
    dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    proj: Arc<ResolvedRepo>,
}

/// Private `alice/proj`, with `mia` a maintainer, `bob` a developer, `carol` a
/// reporter and `gus` a guest, and `eve` nobody there: the branches `main` (the
/// default one) and `topic` and the tag `v1`. The branch `gone` is protected and
/// `old` a required reviewer, neither there any more.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let alice = account(&ctx, "alice", None).await;
    for name in ["mia", "bob", "carol", "gus", "eve"] {
        account(&ctx, name, None).await;
    }
    let owner = Some(OwnerRef::User(alice.uid));
    let proj = repo::create(&ctx, "alice/proj", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    for (user, permission) in [
        ("mia", Permission::Maintainer),
        ("bob", Permission::Developer),
        ("carol", Permission::Reporter),
        ("gus", Permission::Guest),
    ] {
        let _ = repo::set_permission(&ctx, &proj.uid, user, Some(permission), Locale::En)
            .await
            .unwrap();
    }
    for name in ["refs/heads/main", "refs/heads/topic", "refs/tags/v1"] {
        point(&proj, name).await;
    }
    change(&ctx, &proj, |config| {
        config.protected_branches = ["gone".to_string()].into();
        config.required_reviewers = ["old".to_string()].into();
    })
    .await;
    World {
        dir,
        ctx,
        proj: Arc::new(proj),
    }
}

/// Private `team/app` of the group `team`, which `alice` and `gil` own and `mia`
/// maintains. `gil` and `mia` are granted owner on the repo itself too, and so is `bob`,
/// who isn't in the group. The branches, the tag and the rules are [`world`]'s, with
/// `main` and `v1` protected, `main` signed and a limit of 50M.
async fn world_in_a_group() -> (World, Group) {
    let mut w = world().await;
    let (alice, _) = access::get_user(w.ctx.backend().as_ref(), &w.ctx.cipher, "alice")
        .await
        .unwrap();
    account(&w.ctx, "gil", None).await;
    let team = group_of(&w.ctx, &alice.unwrap().uid, "team", None).await;
    set_role(&w.ctx, &team, "gil", Some("owner")).await;
    set_role(&w.ctx, &team, "mia", Some("maintainer")).await;
    let app = owned_repo(&w.ctx, "team/app").await;
    for user in ["gil", "mia", "bob"] {
        let _ = repo::set_permission(&w.ctx, &app.uid, user, Some(Permission::Owner), Locale::En)
            .await
            .unwrap();
    }
    for name in ["refs/heads/main", "refs/heads/topic", "refs/tags/v1"] {
        point(&app, name).await;
    }
    w.proj = Arc::new(app);
    guard(&w).await;
    (w, team)
}

async fn guard(w: &World) {
    change(&w.ctx, &w.proj, |config| {
        config.protected_branches = ["gone".to_string(), "main".to_string()].into();
        config.protected_tags = ["v1".to_string()].into();
        config.require_signed_commits = ["main".to_string()].into();
        config.required_reviewers = ["old".to_string()].into();
        config.lfs_max_blob_size = Some("50M".to_string());
    })
    .await;
}

async fn point(repo: &ResolvedRepo, refname: &str) {
    let (mut manifest, etag) = repo.remote.get_latest_manifest().await.unwrap();
    manifest.refs.insert(refname.to_string(), "a".repeat(40));
    manifest.head.get_or_insert_with(|| "refs/heads/main".to_string());
    let _ = repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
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

async fn call(
    ctx: &Arc<AppContext>,
    method: Method,
    uri: &str,
    bearer: &str,
    body: &Value,
    if_match: Option<&str>,
) -> Page {
    let app = axum::Router::new().merge(api::router(ctx)).with_state(Arc::clone(ctx));
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/_api/v1/repos/{uri}"))
        .header(header::HOST, "gq.example")
        .header(header::AUTHORIZATION, bearer);
    if let Some(tag) = if_match {
        request = request.header(header::IF_MATCH, tag);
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
        bearer(&self.ctx, username, &self.proj.uid, Permission::Owner, RULES, &[]).await
    }

    async fn view(&self, bearer: &str) -> Page {
        let uri = format!("{}/rules", self.proj.uid);
        call(&self.ctx, Method::GET, &uri, bearer, &Value::Null, None).await
    }

    async fn patch(&self, bearer: &str, path: &str, body: &Value) -> Page {
        let uri = format!("{}/{path}", self.proj.uid);
        call(&self.ctx, Method::PATCH, &uri, bearer, body, None).await
    }

    async fn config(&self) -> RepoConfig {
        self.proj.remote.get_repo_config().await.unwrap().0
    }

    async fn head(&self) -> Option<String> {
        self.proj.remote.get_latest_manifest().await.unwrap().0.head
    }

    /// The instance's trail of the repo, newest first, as action and detail.
    async fn trail(&self) -> Vec<(String, String)> {
        let repo = self.config().await.full_name;
        let entries = audit::list_recent(&self.ctx.backend(), &self.ctx.cipher).await.unwrap();
        entries
            .into_iter()
            .filter(|entry| entry.target == repo)
            .map(|entry| (entry.action, entry.detail.unwrap_or_default()))
            .collect()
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

#[track_caller]
fn assert_ok(page: &Page) -> Value {
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    parsed(page)
}

#[tokio::test]
async fn a_maintainer_changes_every_rule_and_each_change_is_audited() {
    let w = world().await;
    let mia = w.token("mia").await;
    let before = assert_ok(&w.view(&mia).await);
    assert_eq!(before["protected_branches"], json!(["gone"]));
    assert_eq!(before["permission"], "maintainer");
    assert_eq!(before["can"], json!(["read", "admin"]));

    let asked = json!({
        "topics": ["rust", "cli"],
        "is_template": true,
        "lfs_max_blob_size": "50M",
        // One that is gone may stay, or nothing could be added beside it.
        "protected_branches": ["main", "gone"],
        "protected_tags": ["v1"],
        "require_signed_commits": ["topic"],
        "required_reviewers": ["carol", "old", "alice"],
    });
    let dry = assert_ok(&w.patch(&mia, "rules?dry_run=true", &asked).await);
    assert_eq!(dry["protected_branches"], json!(["gone", "main"]));
    assert_eq!(assert_ok(&w.view(&mia).await), before);
    assert!(w.trail().await.is_empty());

    let answer = assert_ok(&w.patch(&mia, "rules", &asked).await);
    assert_eq!(answer, assert_ok(&w.view(&mia).await));
    let config = w.config().await;
    let set = |names: &[&str]| names.iter().map(ToString::to_string).collect::<BTreeSet<_>>();
    assert_eq!(config.topics, set(&["cli", "rust"]));
    assert_eq!(config.protected_branches, set(&["gone", "main"]));
    assert_eq!(config.protected_tags, set(&["v1"]));
    assert_eq!(config.require_signed_commits, set(&["topic"]));
    assert_eq!(config.required_reviewers, set(&["alice", "carol", "old"]));
    assert_eq!(
        (config.lfs_max_blob_size.as_deref(), config.is_template),
        (Some("50M"), true)
    );
    let trail = w.trail().await;
    assert_eq!(trail.len(), 7, "{trail:?}");
    for (action, detail) in [
        ("repo.set_topics", "cli, rust"),
        ("repo.set_conf", "is_template=true"),
        ("repo.set_lfs_max_blob_size", "50M"),
        ("repo.set_protected_branches", "gone, main"),
        ("repo.set_protected_tags", "v1"),
        ("repo.set_require_signed_commits", "topic"),
        ("repo.set_required_reviewers", "alice, carol, old"),
    ] {
        let entry = trail.iter().find(|(recorded, _)| recorded == action);
        let (_, recorded) = entry.unwrap_or_else(|| panic!("no {action}: {trail:?}"));
        assert!(
            recorded.contains(detail) && recorded.contains("by=token:"),
            "{recorded}"
        );
    }

    // `null` and what isn't there leave a rule alone; the same again is no change.
    for body in [
        json!({}),
        json!({ "protected_branches": null, "required_reviewers": null }),
        asked,
    ] {
        assert_ok(&w.patch(&mia, "rules", &body).await);
    }
    assert_eq!(w.trail().await.len(), 7);

    let cleared = json!({ "lfs_max_blob_size": "", "protected_tags": [] });
    let answer = assert_ok(&w.patch(&w.token("alice").await, "rules", &cleared).await);
    assert_eq!(
        (&answer["lfs_max_blob_size"], &answer["protected_tags"]),
        (&Value::Null, &json!([]))
    );
    assert_eq!(answer["protected_branches"], json!(["gone", "main"]));
    assert_eq!(w.trail().await.len(), 9);
}

#[tokio::test]
async fn the_default_branch_is_one_the_repo_has() {
    let w = world().await;
    let alice = w.token("alice").await;
    let topic = json!({ "default_branch": "topic" });
    assert_ok(&w.patch(&alice, "default-branch?dry_run=true", &topic).await);
    assert_eq!(w.head().await.as_deref(), Some("refs/heads/main"));
    for body in [
        json!({ "default_branch": "nowhere" }),
        json!({ "default_branch": "" }),
        json!({ "default_branch": "refs/heads/topic" }),
        json!({ "default_branch": "../tags/v1" }),
        json!({ "default_branch": "v1" }),
        json!({}),
        json!({ "default_branch": "topic", "force": true }),
    ] {
        let page = w.patch(&alice, "default-branch", &body).await;
        assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", &body.to_string());
    }
    assert_eq!(w.head().await.as_deref(), Some("refs/heads/main"));
    assert!(w.trail().await.is_empty());

    for _ in 0..2 {
        let answer = assert_ok(&w.patch(&alice, "default-branch", &topic).await);
        assert_eq!(answer["default_branch"], "topic");
    }
    assert_eq!(w.head().await.as_deref(), Some("refs/heads/topic"));
    let trail = w.trail().await;
    assert_eq!(trail.len(), 1, "{trail:?}");
    assert_eq!(trail[0].0, "repo.set_default_branch");
}

#[tokio::test]
async fn only_a_maintainer_with_rules_write_over_the_whole_repo_may() {
    let w = world().await;
    let uid = &w.proj.uid;
    let grant = ApiGrant {
        scopes: [ApiScope::RepoAdmin, ApiScope::RepoMerge, ApiScope::TrackerWrite].into(),
        ..ApiGrant::default()
    };
    let older: Vec<_> = grant
        .translated()
        .permissions
        .clone()
        .into_iter()
        .filter(|(subject, _)| *subject != Subject::RepoCreate)
        .collect();
    let alone = &[(Subject::Rules, Level::Write)];
    let (owner, forbidden) = (Permission::Owner, StatusCode::FORBIDDEN);
    let before = w.config().await;
    for (what, user, ceiling, held, paths, status) in [
        ("without rules:write", "alice", owner, &older[..], &[][..], forbidden),
        ("a developer's", "bob", owner, RULES, &[], forbidden),
        ("a reporter's", "carol", owner, RULES, &[], forbidden),
        ("a low ceiling", "alice", Permission::Developer, RULES, &[], forbidden),
        ("confined to a path", "alice", owner, RULES, &["src"], forbidden),
        ("rules alone, confined", "alice", owner, alone, &["src"], forbidden),
        ("a guest's", "gus", owner, RULES, &[], StatusCode::NOT_FOUND),
        (
            "neither",
            "alice",
            owner,
            &[(Subject::Issues, Level::Write)],
            &[],
            StatusCode::NOT_FOUND,
        ),
    ] {
        let bearer = bearer(&w.ctx, user, uid, ceiling, held, paths).await;
        for page in [
            w.view(&bearer).await,
            w.patch(&bearer, "rules", &json!({ "protected_branches": [] })).await,
            w.patch(&bearer, "default-branch", &json!({ "default_branch": "topic" }))
                .await,
            w.patch(&bearer, "default-branch", &json!({ "default_branch": "none" }))
                .await,
        ] {
            assert_eq!(page.status, status, "{what}: {}", page.body);
            assert!(!page.body.contains("gone"), "{what}: {}", page.body);
        }
    }
    assert_eq!(w.config().await, before);
    assert_eq!(w.head().await.as_deref(), Some("refs/heads/main"));

    let alone = bearer(&w.ctx, "mia", uid, Permission::Maintainer, alone, &[]).await;
    assert_ok(&w.patch(&alone, "rules", &json!({ "topics": ["x"] })).await);
}

#[tokio::test]
async fn a_rule_that_can_not_be_leaves_every_other_as_it_was() {
    let w = world().await;
    let mia = w.token("mia").await;
    let before = w.config().await;
    let many: Vec<String> = (0..1001).map(|n| format!("t{n}")).collect();
    for (field, value) in [
        ("protected_branches", json!(["main", "nowhere"])),
        ("protected_branches", json!(["v1"])),
        ("protected_branches", json!([""])),
        ("protected_branches", json!(["main,topic"])),
        ("protected_branches", json!(["main\n"])),
        ("protected_branches", json!("main")),
        ("protected_branches", json!(many)),
        ("protected_tags", json!(["main"])),
        ("protected_tags", json!(["x".repeat(256)])),
        ("require_signed_commits", json!(["gone"])),
        // Who doesn't exist, has nothing there, or can't read the code: one answer.
        ("required_reviewers", json!(["nobody"])),
        ("required_reviewers", json!(["eve"])),
        ("required_reviewers", json!(["gus"])),
        ("required_reviewers", json!(["../alice"])),
        ("required_reviewers", json!(["a/b"])),
        ("lfs_max_blob_size", json!("big")),
        ("lfs_max_blob_size", json!("-1")),
        ("lfs_max_blob_size", json!("5T")),
        ("lfs_max_blob_size", json!("0".repeat(40))),
        ("lfs_max_blob_size", json!(50)),
        ("topics", json!(["Rust"])),
        ("topics", json!(["a b"])),
        ("topics", json!([""])),
        ("topics", json!(["x".repeat(33)])),
        ("topics", json!(many)),
        ("is_template", json!("yes")),
        // Changed elsewhere, or by nobody but a person who confirms it.
        ("visibility", json!("public")),
        ("archived", json!(false)),
        ("default_branch", json!("topic")),
        ("owner", json!("eve")),
    ] {
        let mut body = json!({ "is_template": true, "protected_tags": ["v1"] });
        body[field] = value;
        for query in ["", "?dry_run=true"] {
            let page = w.patch(&mia, &format!("rules{query}"), &body).await;
            assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", &body.to_string());
        }
    }
    let answers: Vec<String> = {
        let mut answers = Vec::new();
        for name in ["nobody", "eve", "gus"] {
            let page = w.patch(&mia, "rules", &json!({ "required_reviewers": [name] })).await;
            answers.push(page.body.replace(name, "NAME"));
        }
        answers
    };
    assert!(answers.iter().all(|answer| *answer == answers[0]), "{answers:?}");
    assert_eq!(w.config().await, before);
    assert!(w.trail().await.is_empty());
}

/// Or a token kept from a protected ref could take the protection off and write then.
#[tokio::test]
async fn only_an_owner_by_an_owners_token_takes_a_protection_off() {
    let w = world().await;
    account(&w.ctx, "root", None).await;
    set_admin(&w.ctx, "root", true).await;
    let _ = repo::set_permission(&w.ctx, &w.proj.uid, "root", Some(Permission::Maintainer), Locale::En)
        .await
        .unwrap();
    change(&w.ctx, &w.proj, |config| {
        config.protected_branches.insert("main".to_string());
        config.protected_tags = ["v1".to_string()].into();
    })
    .await;
    let before = w.config().await;
    let owner = Permission::Owner;
    for (user, ceiling) in [("alice", Permission::Maintainer), ("mia", owner), ("root", owner)] {
        let bearer = bearer(&w.ctx, user, &w.proj.uid, ceiling, RULES, &[]).await;
        for body in [
            json!({ "protected_branches": [] }),
            json!({ "protected_tags": [] }),
            // One for another, and one that isn't there any more.
            json!({ "protected_branches": ["gone", "topic"] }),
            json!({ "protected_branches": ["main"] }),
            json!({ "protected_branches": ["gone", "main", "topic"], "protected_tags": [], "topics": ["x"] }),
        ] {
            for query in ["?dry_run=true", ""] {
                let page = w.patch(&bearer, &format!("rules{query}"), &body).await;
                let what = format!("{user} {ceiling:?} {body}{query}");
                assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &what);
                assert!(page.body.contains("only an owner"), "{what}: {}", page.body);
            }
        }
        assert_eq!(w.config().await, before, "{user}");
        // What takes no protection off is still a maintainer's.
        let kept = json!({ "protected_branches": ["gone", "main"], "required_reviewers": ["old"] });
        assert_ok(&w.patch(&bearer, "rules", &kept).await);
    }
    assert!(w.trail().await.is_empty());

    let more = json!({ "protected_branches": ["gone", "main", "topic"] });
    assert_ok(&w.patch(&w.token("mia").await, "rules", &more).await);
    let none = json!({ "protected_branches": [], "protected_tags": [] });
    assert_ok(&w.patch(&w.token("alice").await, "rules", &none).await);
    let after = w.config().await;
    assert!(after.protected_branches.is_empty() && after.protected_tags.is_empty());
}

/// The other rules that stand between a token and what is pushed or merged.
#[tokio::test]
async fn only_an_owner_by_an_owners_token_loosens_what_guards_a_push_or_a_merge() {
    let w = world().await;
    let guarded = |config: &mut RepoConfig| {
        config.require_signed_commits = ["gone".to_string(), "main".to_string()].into();
        config.required_reviewers = ["carol".to_string(), "old".to_string()].into();
        config.lfs_max_blob_size = Some("50M".to_string());
    };
    change(&w.ctx, &w.proj, guarded).await;
    let loosened = [
        json!({ "require_signed_commits": [] }),
        json!({ "require_signed_commits": ["main"] }),
        json!({ "require_signed_commits": ["gone", "topic"] }),
        json!({ "required_reviewers": [] }),
        json!({ "required_reviewers": ["old"] }),
        json!({ "required_reviewers": ["alice", "carol"] }),
        json!({ "lfs_max_blob_size": "" }),
        json!({ "lfs_max_blob_size": "51M" }),
        json!({ "lfs_max_blob_size": "1G" }),
        json!({ "topics": ["x"], "required_reviewers": ["old"] }),
    ];
    for (user, ceiling) in [("alice", Permission::Maintainer), ("mia", Permission::Owner)] {
        let before = w.config().await;
        let bearer = bearer(&w.ctx, user, &w.proj.uid, ceiling, RULES, &[]).await;
        for body in &loosened {
            for query in ["?dry_run=true", ""] {
                let page = w.patch(&bearer, &format!("rules{query}"), body).await;
                let what = format!("{user} {ceiling:?} {body}{query}");
                assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &what);
                assert!(page.body.contains("only an owner"), "{what}: {}", page.body);
            }
        }
        assert_eq!(w.config().await, before, "{user}");
        // The same limit in another unit, and what is stricter.
        for body in [
            json!({ "lfs_max_blob_size": "51200K" }),
            json!({ "lfs_max_blob_size": "10M" }),
            json!({ "require_signed_commits": ["gone", "main", "topic"] }),
            json!({ "required_reviewers": ["alice", "carol", "old"] }),
        ] {
            assert_ok(&w.patch(&bearer, "rules", &body).await);
        }
        change(&w.ctx, &w.proj, guarded).await;
    }

    let alice = w.token("alice").await;
    for body in &loosened {
        change(&w.ctx, &w.proj, guarded).await;
        assert_ok(&w.patch(&alice, "rules", body).await);
    }
    // One that can't be read refuses every push.
    change(&w.ctx, &w.proj, |config| {
        config.lfs_max_blob_size = Some("big".to_string())
    })
    .await;
    let readable = json!({ "lfs_max_blob_size": "1B" });
    let page = w.patch(&w.token("mia").await, "rules", &readable).await;
    assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "unreadable");
}

/// Who may not push to a protected ref may not take the protection off and push then.
#[tokio::test]
async fn owner_granted_on_the_repo_alone_loosens_no_rule() {
    let (w, _) = world_in_a_group().await;
    let loosened = [
        json!({ "protected_branches": [] }),
        json!({ "protected_branches": ["main"] }),
        json!({ "protected_tags": [] }),
        json!({ "require_signed_commits": [] }),
        json!({ "required_reviewers": [] }),
        json!({ "lfs_max_blob_size": "" }),
    ];
    for user in ["bob", "mia"] {
        let before = w.config().await;
        let bearer = w.token(user).await;
        assert_eq!(assert_ok(&w.view(&bearer).await)["permission"], "owner", "{user}");
        for body in &loosened {
            for query in ["?dry_run=true", ""] {
                let page = w.patch(&bearer, &format!("rules{query}"), body).await;
                let what = format!("{user} {body}{query}");
                assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &what);
                assert!(page.body.contains("only an owner"), "{what}: {}", page.body);
            }
        }
        assert_eq!(w.config().await, before, "{user}");
        let stricter = json!({ "protected_branches": ["gone", "main", "topic"], "lfs_max_blob_size": "10M" });
        assert_ok(&w.patch(&bearer, "rules", &stricter).await);
        guard(&w).await;
    }
    for user in ["alice", "gil"] {
        let bearer = w.token(user).await;
        for body in &loosened {
            guard(&w).await;
            assert_ok(&w.patch(&bearer, "rules?dry_run=true", body).await);
            assert_ok(&w.patch(&bearer, "rules", body).await);
        }
    }
}

/// The API commits to any branch but the default one, so whoever moves that could commit
/// to the one it was.
#[tokio::test]
async fn only_an_owner_by_an_owners_token_changes_the_default_branch() {
    let (w, _) = world_in_a_group().await;
    account(&w.ctx, "root", None).await;
    set_admin(&w.ctx, "root", true).await;
    let owner = Permission::Owner;
    let _ = repo::set_permission(&w.ctx, &w.proj.uid, "root", Some(owner), Locale::En)
        .await
        .unwrap();
    for (user, ceiling) in [
        ("alice", Permission::Maintainer),
        ("mia", owner),
        ("bob", owner),
        ("root", owner),
    ] {
        let bearer = bearer(&w.ctx, user, &w.proj.uid, ceiling, RULES, &[]).await;
        for branch in ["topic", "main", "nowhere"] {
            for query in ["?dry_run=true", ""] {
                let body = json!({ "default_branch": branch });
                let page = w.patch(&bearer, &format!("default-branch{query}"), &body).await;
                let what = format!("{user} {ceiling:?} {body}{query}");
                assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &what);
                assert!(page.body.contains("only an owner"), "{what}: {}", page.body);
            }
        }
    }
    // Not even an owner's token does by the repo's other settings.
    let held = &[(Subject::Contents, Level::Read), (Subject::Settings, Level::Write)];
    let settings = bearer(&w.ctx, "alice", &w.proj.uid, owner, held, &[]).await;
    let (uri, body) = (w.proj.uid.to_string(), json!({ "default_branch": "topic" }));
    let page = call(&w.ctx, Method::PATCH, &uri, &settings, &body, None).await;
    assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", "settings");
    assert_eq!(w.head().await.as_deref(), Some("refs/heads/main"));

    for (user, branch) in [("alice", "topic"), ("gil", "main")] {
        let body = json!({ "default_branch": branch });
        assert_ok(&w.patch(&w.token(user).await, "default-branch", &body).await);
        assert_eq!(w.head().await, Some(format!("refs/heads/{branch}")));
    }
}

#[tokio::test]
async fn a_group_lost_meanwhile_leaves_the_default_branch() {
    refused_whenever_the_group_is_lost("default-branch", &json!({ "default_branch": "topic" })).await;
}

/// Another process takes the group from whoever still has owner on the repo, before any
/// of the times the request looks at the group: as it is let in and as it is stored.
async fn refused_whenever_the_group_is_lost(path: &str, body: &Value) {
    for skips in 0.. {
        let (w, team) = world_in_a_group().await;
        let gil = w.token("gil").await;
        let (config, head) = (w.config().await, w.head().await);
        let elsewhere = Arc::clone(&w.ctx);
        let losing = async move { set_role(&elsewhere, &team, "gil", None).await };
        let racing = Interrupted::new(w.ctx.backend(), Before::Get, ".conf/groups/team.json", losing);
        let racing = Arc::new(racing.skipping(skips));
        let server = Arc::new(AppContext {
            backend: Arc::clone(&racing) as Arc<dyn Backend>,
            cipher: Arc::clone(&w.ctx.cipher),
            ..ctx(&w.dir.path().join("server"))
        });
        let uri = format!("{}/{path}", w.proj.uid);
        let page = call(&server, Method::PATCH, &uri, &gil, body, None).await;
        if !racing.happened().await {
            assert_ok(&page);
            assert!(skips >= 2, "asked {skips} times");
            return;
        }
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &format!("{path}, {skips}"));
        assert_eq!((w.config().await, w.head().await), (config, head), "{path}, {skips}");
    }
}

#[tokio::test]
async fn a_group_lost_meanwhile_loosens_no_rule() {
    refused_whenever_the_group_is_lost("rules", &json!({ "protected_tags": [] })).await;
}

/// Another process lowers the token once the request is let in.
#[tokio::test]
async fn a_token_lowered_meanwhile_takes_no_protection_off() {
    for lowered in [false, true] {
        let w = world().await;
        let (alice, _) = access::get_user(w.ctx.backend().as_ref(), &w.ctx.cipher, "alice")
            .await
            .unwrap();
        let alice = alice.unwrap().uid;
        let grant = ApiGrant {
            permissions: RULES.iter().copied().collect(),
            ..ApiGrant::default()
        };
        let repos = |ceiling| BTreeMap::from([(w.proj.uid.clone(), ceiling)]);
        let made = pat::create_api(
            &w.ctx,
            &alice,
            "agent",
            repos(Permission::Owner),
            grant,
            Lifetime::Default,
        );
        let (token, secret) = made.await.unwrap().unwrap();
        let (elsewhere, lower) = (Arc::clone(&w.ctx), repos(Permission::Maintainer));
        let first = async move {
            if !lowered {
                return;
            }
            let edit = Edit {
                repos: Some(lower),
                ..Edit::default()
            };
            let edited = pat::edit(&elsewhere, &alice, token.uid.as_str(), &edit, Widening::Refused).await;
            assert!(matches!(edited, Ok(EditOutcome::Edited(_))), "{edited:?}");
        };
        let server = w.interrupted(Before::Get, ".conf/users/carol.json", first);

        let uri = format!("{}/rules", w.proj.uid);
        // Whether carol may review is looked up between the first check and the write.
        let body = json!({ "protected_branches": [], "required_reviewers": ["carol", "old"] });
        let page = call(&server, Method::PATCH, &uri, &format!("Bearer {secret}"), &body, None).await;
        if lowered {
            assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "lowered");
        } else {
            assert_ok(&page);
        }
        assert_eq!(w.config().await.protected_branches.contains("gone"), lowered);
    }
}

/// As the settings pages do: what moves a ref is refused, the rest isn't.
#[tokio::test]
async fn an_archived_repo_keeps_its_default_branch() {
    let w = world().await;
    let alice = w.token("alice").await;
    change(&w.ctx, &w.proj, |config| config.archived = true).await;
    for query in ["", "?dry_run=true"] {
        let path = format!("default-branch{query}");
        let page = w.patch(&alice, &path, &json!({ "default_branch": "topic" })).await;
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "archived");
        assert!(page.body.contains("archived"), "{}", page.body);
    }
    assert_eq!(w.head().await.as_deref(), Some("refs/heads/main"));
    assert_ok(&w.patch(&alice, "rules", &json!({ "topics": ["old"] })).await);
    assert!(w.config().await.archived);
}

#[tokio::test]
async fn if_match_holds_a_change_to_the_rules_it_was_decided_on() {
    let w = world().await;
    let mia = w.token("mia").await;
    let uri = format!("{}/rules", w.proj.uid);
    let tag = async || {
        let page = w.view(&mia).await;
        page.headers[header::ETAG].to_str().unwrap().to_string()
    };
    let first = tag().await;
    // What a push leaves in the config is no change of the rules.
    change(&w.ctx, &w.proj, |config| config.last_push = Some(1)).await;
    let body = json!({ "protected_branches": ["gone", "main"] });
    let page = call(&w.ctx, Method::PATCH, &uri, &mia, &body, Some(&first)).await;
    assert_ok(&page);
    assert_eq!(page.headers[header::ETAG].to_str().unwrap(), tag().await);

    let body = json!({ "protected_branches": [] });
    let page = call(&w.ctx, Method::PATCH, &uri, &mia, &body, Some(&first)).await;
    assert_error(&page, StatusCode::PRECONDITION_FAILED, "precondition_failed", "stale");
    assert!(w.config().await.protected_branches.contains("main"));
}

/// Another process protects a branch, archives the repo or takes the caller's
/// tier right before the change is stored.
#[tokio::test]
async fn a_change_that_lands_first_wins() {
    let w = world().await;
    let alice = w.token("alice").await;
    let (elsewhere, proj) = (Arc::clone(&w.ctx), Arc::clone(&w.proj));
    let server = w.racing(&format!("repos/{}/.conf/config.json", w.proj.uid), async move {
        change(&elsewhere, &proj, |config| {
            config.protected_branches.insert("main".to_string());
        })
        .await;
    });
    let uri = format!("{}/rules", w.proj.uid);
    let body = json!({ "protected_branches": [] });
    let page = call(&server, Method::PATCH, &uri, &alice, &body, None).await;
    assert_error(&page, StatusCode::CONFLICT, "edit_conflict", "rules");
    assert!(w.config().await.protected_branches.contains("main"));

    for archives in [true, false] {
        let (w, team) = world_in_a_group().await;
        let gil = w.token("gil").await;
        let (elsewhere, proj) = (Arc::clone(&w.ctx), Arc::clone(&w.proj));
        let server = w.racing(&format!("repos/{}/refs.json", w.proj.uid), async move {
            if archives {
                change(&elsewhere, &proj, |config| config.archived = true).await;
            } else {
                set_role(&elsewhere, &team, "gil", None).await;
            }
            // The write that loses to this one asks again.
            point(&proj, "refs/heads/other").await;
        });
        let uri = format!("{}/default-branch", w.proj.uid);
        let body = json!({ "default_branch": "topic" });
        let page = call(&server, Method::PATCH, &uri, &gil, &body, None).await;
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "default branch");
        assert_eq!(w.head().await.as_deref(), Some("refs/heads/main"));
        assert!(
            w.trail()
                .await
                .iter()
                .all(|(action, _)| action != "repo.set_default_branch")
        );
    }
}

impl World {
    /// Another process over the same bucket, where `first` happens right before
    /// `key` is written.
    fn racing(&self, key: &str, first: impl Future<Output = ()> + Send + 'static) -> Arc<AppContext> {
        self.interrupted(Before::Put, key, first)
    }

    /// [`Self::racing`], with `first` right before what `before` says of `key`.
    fn interrupted(
        &self,
        before: Before,
        key: &str,
        first: impl Future<Output = ()> + Send + 'static,
    ) -> Arc<AppContext> {
        let backend = Interrupted::new(self.ctx.backend(), before, key.to_string(), first);
        Arc::new(AppContext {
            backend: Arc::new(backend) as Arc<dyn Backend>,
            cipher: Arc::clone(&self.ctx.cipher),
            ..ctx(&self.dir.path().join("server"))
        })
    }
}

/// Somebody else's repo answers as one that never was, for the same reads.
#[tokio::test]
async fn a_hidden_repo_answers_and_costs_what_a_missing_one_does() {
    let w = world().await;
    let dave = account(&w.ctx, "dave", None).await.uid;
    let own = group_of(&w.ctx, &dave, "own", None).await;
    for held in [RULES, &[(Subject::Contents, Level::Read)]] {
        let selection = Selection {
            repos: BTreeMap::new(),
            namespaces: [(own.uid.clone(), Permission::Maintainer)].into(),
        };
        let grant = ApiGrant {
            permissions: held.iter().copied().collect(),
            ..ApiGrant::default()
        };
        let made = pat::create_over(&w.ctx, &dave, "agent", selection, Some(grant), Lifetime::Default).await;
        let bearer = format!("Bearer {}", made.unwrap().unwrap().1);
        // Its first use is written down, which is no part of the comparison.
        w.view(&bearer).await;
        for (method, path, body) in [
            (Method::GET, "rules", Value::Null),
            (Method::PATCH, "rules", json!({ "topics": ["x"] })),
            (Method::PATCH, "default-branch", json!({ "default_branch": "topic" })),
        ] {
            let mut answers = Vec::new();
            for uid in [&w.proj.uid, &Uid::new()] {
                let dir = tempfile::tempdir().unwrap();
                let counted = Counted::over(&w.ctx, dir.path()).await;
                counted.reset();
                let uri = format!("{uid}/{path}");
                let page = call(&counted.ctx, method.clone(), &uri, &bearer, &body, None).await;
                assert_error(&page, StatusCode::NOT_FOUND, "not_found", path);
                answers.push((page.body, counted.reads().await));
            }
            assert_eq!(answers[0], answers[1], "{method} {path}");
        }
    }
}
