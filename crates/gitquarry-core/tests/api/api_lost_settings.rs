//! A change of settings, accounts, groups or tokens, with what lets it through
//! taken away by another process once the request is let in: nothing of it is
//! stored.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Edit, Lifetime, Widening};
use gitquarry_core::auth::entities::{ApiGrant, Group, Permission, User};
use gitquarry_core::auth::token_permissions::{Level, Permissions, Subject, Within};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, audit, settings};
use gitquarry_core::webhooks::{WebhookEvent, WebhookId};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::namespaces::{group_of, set_role};
use gitquarry_test_support::webhooks::webhook_to;
use gitquarry_test_support::{Page, account, ctx, send};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Loss {
    Nothing,
    /// The token revoked.
    Token,
    /// The token left with nothing but reading code.
    Narrowed,
    /// Its owner no longer maintains the repo, owns the group or is an admin.
    Role,
}

const LOSSES: [Loss; 4] = [Loss::Nothing, Loss::Token, Loss::Narrowed, Loss::Role];

const HELD: &[(Subject, Level)] = &[
    (Subject::Contents, Level::Read),
    (Subject::Settings, Level::Write),
    (Subject::Rules, Level::Write),
    (Subject::Webhooks, Level::Write),
    (Subject::Members, Level::Write),
    (Subject::Groups, Level::Write),
    (Subject::AdminUsers, Level::Write),
    (Subject::AdminGroups, Level::Write),
    (Subject::AdminTokens, Level::Write),
];

/// The bucket as `alice`, an admin, and `mia`, who maintains `alice/proj` and owns
/// `team` with `team/sub` in it, change it.
struct World {
    dir: tempfile::TempDir,
    /// Another process on the same bucket.
    elsewhere: Arc<AppContext>,
    proj: Arc<ResolvedRepo>,
    team: Group,
    sub: Group,
    bob: User,
    /// A token of `bob`'s.
    his: Uid,
    /// A webhook of `alice/proj`.
    hook: WebhookId,
}

/// One change: who asks for it, and what is read once they were let in.
struct Asked {
    by: &'static str,
    method: Method,
    path: String,
    body: Value,
    reads: String,
    /// The object it writes.
    writes: String,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = ctx(&dir.path().join("elsewhere"));
    account(&elsewhere, "alice", None).await;
    set_admin(&elsewhere, true).await;
    let mia = account(&elsewhere, "mia", None).await;
    let bob = account(&elsewhere, "bob", None).await;
    let proj = repo::create(&elsewhere, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    for (user, tier) in [("mia", Permission::Maintainer), ("bob", Permission::Developer)] {
        let _ = repo::set_permission(&elsewhere, &proj.uid, user, Some(tier), Locale::En)
            .await
            .unwrap();
    }
    let team = group_of(&elsewhere, &mia.uid, "team", None).await;
    let sub = group_of(&elsewhere, &bob.uid, "sub", Some(&team)).await;
    let (his, _) = token(&elsewhere, &proj.uid, &bob, &[(Subject::Contents, Level::Read)]).await;
    let url = "https://hooks.example.com/";
    let hook = webhook_to(&elsewhere, &proj.uid, url, &[WebhookEvent::Push]).await.id;
    World {
        dir,
        elsewhere: Arc::new(elsewhere),
        proj: Arc::new(proj),
        team,
        sub,
        bob,
        his,
        hook,
    }
}

async fn stored(ctx: &AppContext, username: &str) -> (User, Option<String>) {
    let (user, etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    (user.unwrap(), etag)
}

/// The flag and nothing else: `/_users` revokes the tokens that need it as well.
async fn set_admin(ctx: &AppContext, is_admin: bool) {
    let (mut alice, etag) = stored(ctx, "alice").await;
    alice.is_admin = is_admin;
    let _ = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &alice, etag.as_deref())
        .await
        .unwrap();
}

async fn token(ctx: &AppContext, repo: &Uid, owner: &User, held: &[(Subject, Level)]) -> (Uid, String) {
    let grant = ApiGrant {
        permissions: held.iter().copied().collect(),
        groups: Some(Within::Own),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(repo.clone(), Permission::Owner)]);
    let made =
        gitquarry_test_support::token_made_as_admin(ctx, &owner.uid, "agent", repos, grant, Lifetime::Default).await;
    let (token, secret) = made.unwrap().unwrap();
    (token.uid, secret)
}

async fn lose(ctx: &AppContext, proj: &ResolvedRepo, team: &Group, by: &User, token: &Uid, loss: Loss) {
    match loss {
        Loss::Nothing => {}
        Loss::Token => pat::revoke(ctx, &by.uid, token.as_str(), false).await.unwrap(),
        Loss::Narrowed => {
            let edit = Edit {
                permissions: Some(Permissions {
                    levels: BTreeMap::from([(Subject::Contents, Level::Read)]),
                    ..Permissions::default()
                }),
                ..Edit::default()
            };
            let edited = pat::edit(ctx, &by.uid, token.as_str(), &edit, Widening::Refused).await;
            edited.unwrap();
        }
        Loss::Role if by.username == "alice" => set_admin(ctx, false).await,
        Loss::Role => {
            let developer = Some(Permission::Developer);
            let _ = repo::set_permission(ctx, &proj.uid, "mia", developer, Locale::En)
                .await
                .unwrap();
            set_role(ctx, team, "mia", Some("maintainer")).await;
        }
    }
}

impl World {
    async fn bytes(&self, key: &str) -> Vec<u8> {
        self.elsewhere.backend().get(key).await.unwrap_or_default().0
    }

    /// Asks for `change`, whose sender loses `loss` right before what it reads
    /// is. Answers with that and whether it was stored.
    async fn ask(&self, change: &Asked, loss: Loss) -> (Page, bool) {
        let (by, _) = stored(&self.elsewhere, change.by).await;
        let (token, secret) = token(&self.elsewhere, &self.proj.uid, &by, HELD).await;
        let before = Arc::new(OnceLock::new());
        let losing = {
            let (ctx, proj, team) = (Arc::clone(&self.elsewhere), Arc::clone(&self.proj), self.team.clone());
            let (before, writes) = (Arc::clone(&before), change.writes.clone());
            async move {
                lose(&ctx, &proj, &team, &by, &token, loss).await;
                let now = ctx.backend().get(&writes).await.unwrap_or_default().0;
                before.set(now).unwrap();
            }
        };
        let racing = Interrupted::new(self.elsewhere.backend(), Before::Get, change.reads.clone(), losing);
        let server = Arc::new(AppContext {
            backend: Arc::new(racing) as Arc<dyn Backend>,
            cipher: Arc::clone(&self.elsewhere.cipher),
            ..ctx(&self.dir.path().join("server"))
        });
        let app = axum::Router::new().merge(api::router(&server)).with_state(server);
        let body = if change.body.is_null() {
            Body::empty()
        } else {
            Body::from(change.body.to_string())
        };
        let request = Request::builder()
            .method(change.method.clone())
            .uri(format!("/_api/v1/{}", change.path))
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .body(body)
            .unwrap();
        let page = send(&app, request).await;
        let before = before.get();
        let before = before.unwrap_or_else(|| panic!("{} was never read: {}", change.reads, page.body));
        let written = self.bytes(&change.writes).await != *before;
        (page, written)
    }

    fn user_key(name: &str) -> String {
        format!(".conf/users/{name}.json")
    }

    fn changes(&self) -> Vec<Asked> {
        let (proj, team, sub, bob, his) = (&self.proj.uid, &self.team.uid, &self.sub, &self.bob.uid, &self.his);
        let config = format!("repos/{proj}/.conf/config.json");
        let refs = format!("repos/{proj}/refs.json");
        let token = format!(".conf/pat/{his}.json");
        let sub_key = format!(".conf/groups/{}.json", sub.name);
        let asked = |by, method, path: String, body, reads: &str, writes: &str| Asked {
            by,
            method,
            path,
            body,
            reads: reads.to_string(),
            writes: writes.to_string(),
        };
        let bob_key = Self::user_key("bob");
        const NEW_NAME: &str = ".conf/index/repo-name/YS1uZXctb25l.json";
        let new = "a-new-one";
        let new_key = Self::user_key(new);
        let hook_key = format!("repos/{proj}/webhooks/{}.json", self.hook);
        vec![
            asked(
                "mia",
                Method::PATCH,
                format!("repos/{proj}/rules"),
                json!({ "required_reviewers": ["bob"] }),
                &bob_key,
                &config,
            ),
            asked(
                "mia",
                Method::PATCH,
                format!("repos/{proj}"),
                json!({ "description": "taken" }),
                &refs,
                &config,
            ),
            asked(
                "mia",
                Method::PATCH,
                format!("groups/{}", sub.uid),
                json!({ "description": "taken" }),
                &sub_key,
                &sub_key,
            ),
            asked(
                "mia",
                Method::POST,
                format!("groups/{team}/members"),
                json!({ "user": bob.as_str(), "role": "developer" }),
                &bob_key,
                ".conf/groups/team.json",
            ),
            asked(
                "mia",
                Method::POST,
                "groups".to_string(),
                json!({ "name": "infra", "parent": team.as_str() }),
                // Whether a repo has `team/infra`, and further down `a-new-one`.
                ".conf/index/repo-name/dGVhbS9pbmZyYQ.json",
                ".conf/groups/team/infra.json",
            ),
            asked(
                "alice",
                Method::POST,
                "groups".to_string(),
                json!({ "name": new }),
                NEW_NAME,
                &format!(".conf/groups/{new}.json"),
            ),
            asked(
                "alice",
                Method::PATCH,
                format!("users/{bob}"),
                json!({ "storage_quota_bytes": 4096 }),
                &bob_key,
                &bob_key,
            ),
            asked(
                "alice",
                Method::POST,
                "users".to_string(),
                json!({ "username": new }),
                NEW_NAME,
                &new_key,
            ),
            asked(
                "alice",
                Method::DELETE,
                format!("tokens/{his}"),
                Value::Null,
                &token,
                &token,
            ),
            asked(
                "alice",
                Method::PATCH,
                format!("tokens/{his}"),
                json!({ "expires_days": 1 }),
                &token,
                &token,
            ),
            asked(
                "mia",
                Method::POST,
                format!("repos/{proj}/members"),
                json!({ "user": bob.as_str(), "role": "reporter" }),
                &bob_key,
                &bob_key,
            ),
            asked(
                "mia",
                Method::DELETE,
                format!("repos/{proj}/members/{bob}"),
                Value::Null,
                &bob_key,
                &bob_key,
            ),
            asked(
                "mia",
                Method::DELETE,
                format!("repos/{proj}/webhooks/{}", self.hook),
                Value::Null,
                &hook_key,
                &hook_key,
            ),
        ]
    }
}

/// What is wrong with the outcome of a change that lost `loss`, if anything is.
fn misjudged(page: &Page, loss: Loss, written: bool, audited: bool) -> Option<&'static str> {
    if loss == Loss::Nothing {
        return (!page.status.is_success() || !written || !audited).then_some("not stored or not audited");
    }
    if written || audited {
        return Some("stored or audited all the same");
    }
    let expected: &[StatusCode] = match loss {
        Loss::Token => &[StatusCode::UNAUTHORIZED],
        _ => &[StatusCode::FORBIDDEN, StatusCode::NOT_FOUND],
    };
    (!expected.contains(&page.status)).then_some("refused with another status")
}

#[tokio::test]
async fn a_change_is_stored_only_if_its_sender_still_may() {
    let mut wrong = Vec::new();
    for change in 0..world().await.changes().len() {
        for loss in LOSSES {
            let w = world().await;
            let change = w.changes().swap_remove(change);

            let (page, written) = w.ask(&change, loss).await;

            let trail = audit::list_recent(&w.elsewhere.backend(), &w.elsewhere.cipher)
                .await
                .unwrap();
            if let Some(problem) = misjudged(&page, loss, written, !trail.is_empty()) {
                let (method, path) = (change.method, change.path);
                wrong.push(format!(
                    "{method} {path}, {loss:?}: {problem}: {} {}",
                    page.status, page.body
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The settings change on an archived repo too, so the check as they are stored
/// lets them.
#[tokio::test]
async fn the_rules_of_an_archived_repo_still_change() {
    let w = world().await;
    let (mut config, etag) = w.proj.remote.get_repo_config().await.unwrap();
    config.archived = true;
    let ctx = &w.elsewhere;
    let backend = ctx.backend();
    let (uid, etag) = (w.proj.uid.as_str(), etag.as_deref());
    let _ = settings::put_repo_config(backend.as_ref(), uid, &config, etag, &ctx.cipher)
        .await
        .unwrap();

    let (page, written) = w.ask(&w.changes().swap_remove(0), Loss::Nothing).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(written);
}
