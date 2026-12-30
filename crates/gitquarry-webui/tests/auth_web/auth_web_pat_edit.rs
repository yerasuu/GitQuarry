//! `/_account/pat?edit=<uid>`: a token changed without a new secret, through
//! `router()` with a real session. What gives it more asks for the password.

use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{CreateIn, Permissions, Within};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::namespaces::group_of;
use gitquarry_test_support::{PASSWORD, Session, ctx, user};
use s3db::Entity;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

const PAT: &str = "/_account/pat";

struct Env {
    ctx: Arc<AppContext>,
    app: axum::Router,
    alice: Session,
    proj: Uid,
    secret_repo: Uid,
}

impl Env {
    /// alice with `alice/proj` and `alice/web`, and bob with `bob/secret`,
    /// which alice can't see. Owned by them, since the form lists repositories
    /// from their owner's index.
    async fn new(root: &Path) -> Env {
        let ctx = Arc::new(ctx(root));
        user(&ctx, "alice", false).await;
        user(&ctx, "bob", false).await;
        let repo = async |name: &str| {
            let namespace = name.split('/').next().unwrap();
            let owner = access::get_user(ctx.backend().as_ref(), &ctx.cipher, namespace)
                .await
                .unwrap()
                .0
                .unwrap();
            let owner = Some(OwnerRef::User(owner.uid));
            gitquarry_core::domain::repo::create(&ctx, name, None, owner, None, Visibility::Private)
                .await
                .unwrap()
                .unwrap()
                .uid
        };
        let proj = repo("alice/proj").await;
        repo("alice/web").await;
        let secret_repo = repo("bob/secret").await;
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        let alice = Session::login(&app, "alice").await;
        Env {
            ctx,
            app,
            alice,
            proj,
            secret_repo,
        }
    }

    async fn uid_of(&self, username: &str) -> Uid {
        access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap()
            .0
            .unwrap()
            .uid
    }

    /// alice's, `repo:write` over `alice/proj` in `src`, plus whatever `more`
    /// names.
    async fn token(&self, more: &[&Uid]) -> PersonalAccessToken {
        let grant = ApiGrant {
            scopes: BTreeSet::from([ApiScope::RepoWrite]),
            paths: BTreeMap::from([(self.proj.clone(), BTreeSet::from(["src".to_string()]))]),
            ..ApiGrant::default()
        };
        let repos = std::iter::once(&self.proj)
            .chain(more.iter().copied())
            .map(|repo| (repo.clone(), Permission::Developer))
            .collect();
        let owner = self.uid_of("alice").await;
        let (token, _) =
            gitquarry_test_support::token_made_as_admin(&self.ctx, &owner, "agent", repos, grant, Lifetime::Default)
                .await
                .unwrap()
                .unwrap();
        token
    }

    async fn stored(&self, token: &PersonalAccessToken) -> PersonalAccessToken {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
            .unwrap()
    }

    async fn post(&self, token: &PersonalAccessToken, fields: &[(&str, &str)]) -> String {
        let mut all = vec![("pat_action", "edit"), ("uid", token.uid.as_str())];
        all.extend_from_slice(fields);
        let page = self.alice.post(&self.app, PAT, &all).await;
        assert_eq!(page.status, StatusCode::OK);
        page.body
    }

    async fn form(&self, token: &PersonalAccessToken) -> String {
        let page = self.alice.get(&self.app, &format!("{PAT}?edit={}", token.uid)).await;
        assert_eq!(page.status, StatusCode::OK);
        page.body
    }

    async fn edits(&self) -> Vec<String> {
        let entries = audit::list_recent(&self.ctx.backend(), &self.ctx.cipher).await.unwrap();
        entries
            .into_iter()
            .filter(|e| e.action == "pat.edit")
            .map(|e| e.detail.unwrap())
            .collect()
    }
}

/// What the untouched form of [`Env::token`] posts.
const AS_IT_IS: [(&str, &str); 8] = [
    ("label", "agent"),
    ("repo_access:alice/proj", "write"),
    ("permission:contents", "contents:write"),
    ("permission:merge_requests", "merge_requests:write"),
    ("permission:releases", "releases:write"),
    ("permission:fork", "fork:write"),
    ("path_repo:0", "alice/proj"),
    ("path:0", "src"),
];

fn with<'a>(changes: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut fields: Vec<_> = AS_IT_IS
        .into_iter()
        .filter(|(name, _)| !changes.iter().any(|(changed, _)| changed == name))
        .collect();
    fields.extend(changes.iter().filter(|(_, value)| !value.is_empty()));
    fields
}

#[tokio::test]
async fn the_form_opens_filled_in_with_the_token_and_saving_it_untouched_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let token = env.token(&[]).await;

    let list = env.alice.get(&env.app, PAT).await.body;
    assert!(list.contains(&format!("{PAT}?edit={}#edit-token", token.uid)), "{list}");
    let html = env.form(&token).await;
    for filled in [
        r#"id="edit-token""#,
        r#"name="pat_action" value="edit""#,
        r#"value="agent""#,
        r#"<option value="contents:write" selected>"#,
        r#"<option value="write" selected>"#,
        r#"<option value="alice/proj" selected>"#,
        r#"name="path:0" value="src""#,
        r#"name="reauth""#,
    ] {
        assert!(html.contains(filled), "no {filled} in {html}");
    }
    assert!(html.contains(token.expires_at.as_deref().unwrap()), "{html}");
    // The summary is there before any field is touched.
    assert!(html.contains("only inside <code>src</code>"), "{html}");
    // The kind is not on offer, and one form at a time.
    assert!(!html.contains(r#"name="kind""#), "{html}");
    assert!(!html.contains(r#"id="create-token""#), "{html}");
    assert!(!html.contains(&token.token_hash), "{html}");

    let html = env.post(&token, &AS_IT_IS).await;
    assert!(html.contains("flash-ok"), "{html}");
    let stored = env.stored(&token).await;
    assert_eq!(
        (&stored.label, &stored.scopes, &stored.api, &stored.expires_at),
        (&token.label, &token.scopes, &token.api, &token.expires_at)
    );
    assert!(env.edits().await.is_empty());
}

/// A token that creates repos in one place opens and saves as that, and leaves it
/// only for an owner who says who they are.
#[tokio::test]
async fn where_a_token_creates_repos_survives_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let alice = env.uid_of("alice").await;
    let team = group_of(&env.ctx, &alice, "team", None).await;
    let place = CreateIn::Listed(BTreeSet::from([team.uid.clone()]));
    let grant = ApiGrant::from(Permissions {
        create_in: Some(place.clone()),
        ..Permissions::from(BTreeSet::from([ApiScope::RepoCreate]))
    });
    let made = pat::create_api(&env.ctx, &alice, "maker", BTreeMap::new(), grant, Lifetime::Default).await;
    let (token, _) = made.unwrap().unwrap();

    let html = env.form(&token).await;
    for filled in [
        r#"<option value="repo:create" selected>"#,
        r#"<option value="listed" selected>"#,
        r#"name="create_at:team" value="1" checked"#,
    ] {
        assert!(html.contains(filled), "no {filled} in {html}");
    }
    let base = [("label", "maker"), ("permission:repo", "repo:create")];
    let save = async |extra: &[(&str, &str)]| env.post(&token, &[&base, extra].concat()).await;
    let html = save(&[("create_in", "listed"), ("create_at:team", "1")]).await;
    assert!(html.contains("flash-ok"), "{html}");
    assert!(env.edits().await.is_empty());

    for wider in [
        &[("create_in", "own")][..],
        &[("create_at:team", "1"), ("create_at:alice", "1")],
    ] {
        let html = save(wider).await;
        assert!(html.contains("flash-err"), "{html}");
    }
    let held = async || env.stored(&token).await.api.unwrap().create_in;
    assert_eq!(held().await, Some(place));
    let html = save(&[("create_in", "own"), ("reauth", PASSWORD)]).await;
    assert!(html.contains("flash-ok"), "{html}");
    assert_eq!(held().await, Some(CreateIn::Own));
}

/// The form says where packages are held, so what it shows is what it saves.
#[tokio::test]
async fn where_a_token_reaches_packages_survives_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let alice = env.uid_of("alice").await;
    let team = group_of(&env.ctx, &alice, "team", None).await;
    let make = async |places: Option<Within>| {
        let mut grant = ApiGrant {
            scopes: BTreeSet::from([ApiScope::PackagesWrite]),
            ..ApiGrant::default()
        };
        if places.is_some() {
            grant = ApiGrant::from(Permissions {
                packages_in: places,
                ..Permissions::from(grant.scopes)
            });
        }
        let made = pat::create_api(&env.ctx, &alice, "npm", BTreeMap::new(), grant, Lifetime::Default).await;
        made.unwrap().unwrap().0
    };
    let base = [("label", "npm"), ("permission:packages", "packages:write")];

    let place = Within::Listed(BTreeSet::from([team.uid.clone()]));
    let token = make(Some(place.clone())).await;
    let html = env.form(&token).await;
    for filled in [
        r#"<option value="packages:write" selected>"#,
        r#"<option value="listed" selected>"#,
        r#"name="packages_at:team" value="1" checked"#,
    ] {
        assert!(html.contains(filled), "no {filled} in {html}");
    }
    let save =
        async |token: &PersonalAccessToken, extra: &[(&str, &str)]| env.post(token, &[&base, extra].concat()).await;
    let html = save(&token, &[("packages_in", "listed"), ("packages_at:team", "1")]).await;
    assert!(html.contains("flash-ok"), "{html}");
    assert!(env.edits().await.is_empty());

    for refused in [
        &[("packages_in", "own")][..],
        &[("packages_at:team", "1"), ("packages_at:alice", "1")],
        &[],
    ] {
        let html = save(&token, refused).await;
        assert!(html.contains("flash-err"), "{html}");
    }
    let held =
        async |token: &PersonalAccessToken| env.stored(token).await.api.unwrap().translated().packages_in.clone();
    assert_eq!(held(&token).await, Some(place.clone()));
    let html = save(&token, &[("packages_in", "own"), ("reauth", PASSWORD)]).await;
    assert!(html.contains("flash-ok"), "{html}");
    assert_eq!(held(&token).await, Some(Within::Own));

    // One from before this could be said, held to a group with no password.
    let inherited = make(None).await;
    let html = env.form(&inherited).await;
    assert!(html.contains(r#"<option value="own" selected>"#), "{html}");
    let html = save(&inherited, &[("packages_at:team", "1")]).await;
    assert!(html.contains("flash-ok"), "{html}");
    assert_eq!(held(&inherited).await, Some(place));
}

#[tokio::test]
async fn each_field_is_narrowed_without_a_password() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let token = env.token(&[]).await;

    let html = env
        .post(
            &token,
            &with(&[
                ("label", "reader"),
                ("repo_access:alice/proj", "read"),
                ("permission:contents", "contents:read"),
                ("permission:merge_requests", "merge_requests:read"),
                ("permission:releases", "releases:read"),
                ("permission:fork", ""),
                ("path:0", "src/api"),
                ("expires_days", "7"),
            ]),
        )
        .await;
    assert!(html.contains("flash-ok"), "{html}");
    // Back to the create form, with no secret to show.
    assert!(html.contains(r#"id="create-token""#), "{html}");
    assert!(!html.contains("gqpat_"), "{html}");

    let stored = env.stored(&token).await;
    assert_eq!(stored.token_hash, token.token_hash);
    assert_eq!(stored.label, "reader");
    assert_eq!(stored.scopes[&env.proj], Permission::Reporter);
    let grant = stored.api.unwrap();
    assert_eq!(grant.names(), BTreeSet::from([ApiScope::RepoRead]));
    assert_eq!(grant.paths[&env.proj], BTreeSet::from(["src/api".to_string()]));
    assert!(stored.expires_at < token.expires_at);
    let edits = env.edits().await;
    assert_eq!(edits.len(), 1);
    assert!(edits[0].contains("widened=false by=session "), "{edits:?}");
}

#[tokio::test]
async fn giving_more_asks_for_the_password_and_keeps_the_form_until_it_is_right() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;

    for wider in [
        &[("permission:issues", "issues:read")][..],
        &[("repo_access:alice/web", "read")],
        &[("scopes", "alice/proj:owner")],
        &[("path:0", "lib")],
        &[("path_repo:0", ""), ("path:0", "")],
        &[("expires_days", "300")],
    ] {
        let token = env.token(&[]).await;
        let before = env.edits().await.len();
        let mut fields = with(wider);
        let html = env.post(&token, &fields).await;
        assert!(html.contains("flash-err"), "{wider:?}: {html}");
        assert!(html.contains("confirm it is you"), "{wider:?}: {html}");
        assert!(html.contains(r#"id="edit-token""#), "{wider:?}: {html}");

        fields.push(("reauth", "not the password"));
        let html = env.post(&token, &fields).await;
        assert!(html.contains("flash-err"), "{wider:?}: {html}");
        assert!(!html.contains("not the password"), "{wider:?}: {html}");
        let stored = env.stored(&token).await;
        assert_eq!(
            (&stored.scopes, &stored.api, &stored.expires_at),
            (&token.scopes, &token.api, &token.expires_at),
            "{wider:?}"
        );

        fields.pop();
        fields.push(("reauth", PASSWORD));
        let html = env.post(&token, &fields).await;
        assert!(html.contains("flash-ok"), "{wider:?}: {html}");
        let stored = env.stored(&token).await;
        assert_ne!(
            (&stored.scopes, &stored.api, &stored.expires_at),
            (&token.scopes, &token.api, &token.expires_at),
            "{wider:?}"
        );
        assert_eq!(stored.token_hash, token.token_hash);
        let edits = env.edits().await;
        assert_eq!(edits.len(), before + 1, "{edits:?}");
    }
    assert!(
        env.edits()
            .await
            .iter()
            .all(|detail| detail.contains("widened=true by=password "))
    );
}

/// A session can't be used to guess the password past the limit of the login.
/// Being asked for it is no guess.
#[tokio::test]
async fn wrong_passwords_are_counted_with_those_of_the_login() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let token = env.token(&[]).await;
    let fields = with(&[("permission:issues", "issues:read")]);
    let mut guess = fields.clone();
    guess.push(("reauth", "guess"));
    // What the login takes before it slows down.
    const FREE_ATTEMPTS: usize = 5;

    for _ in 0..FREE_ATTEMPTS {
        env.post(&token, &fields).await;
    }
    assert!(env.ctx.login_attempts.penalty("alice").is_zero());
    for _ in 0..FREE_ATTEMPTS {
        env.post(&token, &guess).await;
    }

    assert!(!env.ctx.login_attempts.penalty("alice").is_zero());
    assert_eq!(env.stored(&token).await.api, token.api);
}

#[tokio::test]
async fn only_the_owner_opens_and_saves_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let token = env.token(&[]).await;
    user(&env.ctx, "root", true).await;

    for other in ["bob", "root"] {
        let session = Session::login(&env.app, other).await;
        let html = session.get(&env.app, &format!("{PAT}?edit={}", token.uid)).await.body;
        assert!(
            html.contains("doesn&#39;t exist") || html.contains("doesn't exist"),
            "{html}"
        );
        assert!(!html.contains(r#"id="edit-token""#), "{html}");
        let fields = [
            ("pat_action", "edit"),
            ("uid", token.uid.as_str()),
            ("label", "mine"),
            ("permission:contents", "contents:write"),
            ("reauth", PASSWORD),
        ];
        let html = session.post(&env.app, PAT, &fields).await.body;
        assert!(html.contains("flash-err"), "{other}: {html}");
    }
    assert_eq!(env.stored(&token).await.label, "agent");
}

#[tokio::test]
async fn an_expired_or_revoked_token_has_no_edit() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let token = env.token(&[]).await;
    let backend = env.ctx.backend();
    let (stored, etag) = PersonalAccessToken::get(backend.as_ref(), &env.ctx.cipher, token.uid.as_str())
        .await
        .unwrap();
    let mut stored = stored.unwrap();
    stored.expires_at = Some("2020-01-01T00:00:00Z".to_string());
    let _ = stored
        .put(backend.as_ref(), &env.ctx.cipher, etag.as_deref())
        .await
        .unwrap();
    let mut fields = with(&[("label", "back"), ("expires_days", "30")]);
    fields.push(("reauth", PASSWORD));

    let html = env.form(&token).await;
    assert!(html.contains("has expired"), "{html}");
    assert!(!html.contains("#edit-token"), "{html}");
    let html = env.post(&token, &fields).await;
    assert!(html.contains("has expired"), "{html}");
    let stored = env.stored(&token).await;
    assert_eq!(stored.expires_at.as_deref(), Some("2020-01-01T00:00:00Z"));
    assert_eq!(stored.label, "agent");

    let owner = env.uid_of("alice").await;
    pat::revoke(&env.ctx, &owner, token.uid.as_str(), false).await.unwrap();
    let html = env.post(&token, &fields).await;
    assert!(html.contains("flash-err"), "{html}");
    let left = access::get_pat(backend.as_ref(), &env.ctx.cipher, token.uid.as_str()).await;
    assert!(left.unwrap().is_none());
}

/// The form can't name it without telling its present name, so it says how
/// many there are, and saving doesn't drop one unasked.
#[tokio::test]
async fn a_repo_the_owner_no_longer_sees_is_kept_until_it_is_ticked_off() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let token = env.token(&[&env.secret_repo]).await;

    let html = env.form(&token).await;
    assert!(html.contains(r#"name="drop_unseen""#), "{html}");
    assert!(!html.contains("bob/secret"), "{html}");

    let html = env.post(&token, &with(&[("label", "ci")])).await;
    assert!(html.contains("flash-ok"), "{html}");
    assert_eq!(env.stored(&token).await.scopes, token.scopes);

    env.post(&token, &with(&[("drop_unseen", "1")])).await;
    let left: Vec<_> = env.stored(&token).await.scopes.into_keys().collect();
    assert_eq!(left, std::slice::from_ref(&env.proj));
}

#[tokio::test]
async fn the_summary_says_when_a_change_asks_for_the_password_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let token = env.token(&[]).await;
    let summary = async |changes: &[(&'static str, &'static str)]| {
        let mut fields = with(changes);
        fields.push(("preview", "summary"));
        env.post(&token, &fields).await
    };

    let same = summary(&[]).await;
    assert!(same.starts_with(r#"<div id="pat-summary""#), "{same}");
    assert!(same.contains("only inside <code>src</code>"), "{same}");
    assert!(same.contains(token.expires_at.as_deref().unwrap()), "{same}");
    assert!(!same.contains("more than it has now"), "{same}");
    let wider = summary(&[("permission:issues", "issues:read")]).await;
    assert!(wider.contains("more than it has now"), "{wider}");
    let nothing = summary(&[
        ("permission:contents", ""),
        ("permission:merge_requests", ""),
        ("permission:releases", ""),
        ("permission:fork", ""),
    ])
    .await;
    assert!(nothing.contains("needs at least one permission"), "{nothing}");

    assert_eq!(env.stored(&token).await.api, token.api);
    assert!(env.edits().await.is_empty());
}

/// A git token's form has nothing of the API's, and can't be talked into it.
#[tokio::test]
async fn a_git_token_is_edited_as_one() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let owner = env.uid_of("alice").await;
    let repos = BTreeMap::from([(env.proj.clone(), Permission::Maintainer)]);
    let (token, _) = pat::create(&env.ctx, &owner, "laptop", repos, Lifetime::Default)
        .await
        .unwrap()
        .unwrap();

    let html = env.form(&token).await;
    assert!(html.contains(r#"<option value="maintainer" selected>"#), "{html}");
    assert!(!html.contains(r#"name="permission:"#), "{html}");
    assert!(!html.contains(r#"value="auto""#), "{html}");

    let fields = [
        ("label", "laptop"),
        ("kind", "api"),
        ("permission:admin_users", "admin_users:write"),
        ("scopes", "alice/proj:reporter"),
    ];
    let html = env.post(&token, &fields).await;
    assert!(html.contains("flash-ok"), "{html}");
    let stored = env.stored(&token).await;
    assert!(stored.api.is_none());
    assert_eq!(stored.scopes[&env.proj], Permission::Reporter);
}

/// Renewing a `repo:admin` token of somebody who isn't an instance admin takes
/// the creation it never had off it, and the form still has to keep the rest.
#[tokio::test]
async fn a_repo_admin_token_without_its_creation_is_saved_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoAdmin]),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(env.proj.clone(), Permission::Developer)]);
    let alice = env.uid_of("alice").await;
    let made = pat::create_api(&env.ctx, &alice, "agent", repos, grant, Lifetime::Default).await;
    let (token, _) = made.unwrap().unwrap();
    pat::renew(&env.ctx, &token.uid, None).await.unwrap();
    let renewed = env.stored(&token).await;

    let html = env.form(&renewed).await;
    assert!(html.contains(r#"<option value="settings:write" selected>"#), "{html}");
    assert!(!html.contains(r#"<option value="repo:create" selected>"#), "{html}");
    let html = env
        .post(
            &renewed,
            &[
                ("label", "agent"),
                ("repo_access:alice/proj", "write"),
                ("permission:contents", "contents:write"),
                ("permission:merge_requests", "merge_requests:write"),
                ("permission:releases", "releases:write"),
                ("permission:fork", "fork:write"),
                ("permission:merge", "merge:write"),
                ("permission:settings", "settings:write"),
                ("adds_created", "1"),
            ],
        )
        .await;
    assert!(html.contains("flash-ok"), "{html}");
    assert_eq!(env.stored(&token).await.api, renewed.api);
}
