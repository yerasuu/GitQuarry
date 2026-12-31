//! `/_account/pat` as the permission catalogue, the groups and the personal
//! namespace fill it in: what is offered to whom, that nothing comes chosen and
//! that saving what a form shows takes nothing from a token.

use axum::http::StatusCode;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime, Selection};
use gitquarry_core::auth::entities::{ApiGrant, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Level, Permissions, Subject, Within};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::namespaces::{group_of, set_role};
use gitquarry_test_support::{PASSWORD, Session, ctx, set_admin, stored_holding, user};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

const PAT: &str = "/_account/pat";

struct Env {
    ctx: Arc<gitquarry_core::app::AppContext>,
    app: axum::Router,
    alice: Session,
    uid: Uid,
}

impl Env {
    async fn new(root: &Path) -> Env {
        let ctx = Arc::new(ctx(root));
        user(&ctx, "alice", false).await;
        let uid = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
            .await
            .unwrap()
            .0
            .unwrap()
            .uid;
        let app = gitquarry_webui::webui::router(ctx.clone());
        let alice = Session::login(&app, "alice").await;
        Env { ctx, app, alice, uid }
    }

    async fn page(&self, query: &str) -> String {
        let page = self.alice.get(&self.app, &format!("{PAT}{query}")).await;
        assert_eq!(page.status, StatusCode::OK);
        page.body
    }

    async fn post(&self, fields: &[(&str, &str)]) -> String {
        let page = self.alice.post(&self.app, PAT, fields).await;
        assert_eq!(page.status, StatusCode::OK, "{fields:?}: {}", page.body);
        page.body
    }

    async fn tokens(&self) -> Vec<PersonalAccessToken> {
        access::list_tokens_for_owner(self.ctx.backend().as_ref(), &self.ctx.cipher, &self.uid)
            .await
            .unwrap()
    }
}

/// The markup from `start` to the next `end`.
fn between<'a>(page: &'a str, start: &str, end: &str) -> &'a str {
    let from = page.find(start).unwrap_or_else(|| panic!("no {start} in {page}"));
    &page[from..from + page[from..].find(end).unwrap()]
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let value = tag.split_once(&format!(r#" {name}=""#))?.1;
    Some(&value[..value.find('"').unwrap()])
}

/// What a browser posts when the form `id` of `page` is submitted untouched.
fn as_shown(page: &str, id: &str) -> Vec<(String, String)> {
    let form = between(page, &format!(r#"<form id="{id}""#), "</form>");
    let mut fields = Vec::new();
    for input in form.split("<input").skip(1) {
        let tag = &input[..input.find('>').unwrap()];
        let Some(name) = attribute(tag, "name") else { continue };
        let ticks = matches!(attribute(tag, "type"), Some("checkbox" | "radio"));
        if !ticks || tag.contains(" checked") {
            let value = attribute(tag, "value").unwrap_or_default();
            fields.push((name.to_string(), value.to_string()));
        }
    }
    for select in form.split("<select").skip(1) {
        let select = &select[..select.find("</select>").unwrap()];
        let (tag, options) = select.split_once('>').unwrap();
        let options: Vec<_> = options.split("<option").skip(1).collect();
        let chosen = options
            .iter()
            .find(|option| option[..option.find('>').unwrap()].contains(" selected"))
            .or(options.first())
            .unwrap();
        let chosen = attribute(&chosen[..chosen.find('>').unwrap()], "value").unwrap_or_default();
        fields.push((attribute(tag, "name").unwrap().to_string(), chosen.to_string()));
    }
    fields
}

#[tokio::test]
async fn nothing_comes_chosen() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    group_of(&env.ctx, &env.uid, "team", None).await;

    let fields = as_shown(&env.page("").await, "create-token");
    let given: Vec<_> = fields
        .iter()
        .filter(|(name, value)| {
            let chooses = name.contains(':') && !name.starts_with("path");
            (chooses || name.ends_with("_in") || name == "adds_created") && !value.is_empty()
        })
        .collect();
    assert!(given.is_empty(), "{given:?}");
}

#[tokio::test]
async fn what_the_account_cannot_reach_is_not_offered() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let offered = |page: &str, name: &str| page.contains(&format!(r#"<option value="{name}""#));

    let alone = env.page("").await;
    for entry in CATALOGUE {
        let beyond = entry.name.starts_with("admin_") || entry.name.starts_with("groups:");
        assert_eq!(
            offered(&alone, entry.name),
            entry.available && !beyond,
            "{}",
            entry.name
        );
    }
    assert!(!alone.contains(r#"<option value="instance""#), "{alone}");

    user(&env.ctx, "bob", false).await;
    let bob = access::get_user(env.ctx.backend().as_ref(), &env.ctx.cipher, "bob")
        .await
        .unwrap()
        .0
        .unwrap()
        .uid;
    let theirs = group_of(&env.ctx, &bob, "theirs", None).await;
    set_role(&env.ctx, &theirs, "alice", Some("developer")).await;
    let member = env.page("").await;
    assert!(
        offered(&member, "groups:read") && !offered(&member, "groups:write"),
        "{member}"
    );
    let ceilings = between(&member, r#"name="place_access:theirs""#, "</select>");
    assert!(ceilings.contains(r#"value="write""#), "{ceilings}");
    assert!(!ceilings.contains(r#"value="maintainer""#), "{ceilings}");

    set_admin(&env.ctx, "alice", true).await;
    let admin = env.page("").await;
    assert!(
        offered(&admin, "admin_audit:read") && offered(&admin, "instance"),
        "{admin}"
    );
}

/// The permissions no older name says, and where each is held.
#[tokio::test]
async fn saving_the_form_as_shown_keeps_every_permission_and_place() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    set_admin(&env.ctx, "alice", true).await;
    let team = group_of(&env.ctx, &env.uid, "team", None).await;
    let only = || Some(Within::Listed(BTreeSet::from([team.uid.clone()])));
    let grant = ApiGrant::from(Permissions {
        levels: BTreeMap::from([
            (Subject::Settings, Level::Write),
            (Subject::Groups, Level::Write),
            (Subject::Packages, Level::Read),
            (Subject::RepoCreate, Level::Write),
            (Subject::AdminAudit, Level::Read),
        ]),
        create_in: Some(CreateIn::Instance),
        packages_in: only(),
        groups: only(),
        adds_created: true,
    });
    let selection = Selection {
        namespaces: BTreeMap::from([
            (team.uid.clone(), Permission::Maintainer),
            (env.uid.clone(), Permission::Owner),
        ]),
        ..Selection::default()
    };
    let made = pat::create_over(&env.ctx, &env.uid, "all", selection, Some(grant), Lifetime::Default).await;
    let (token, _) = made.unwrap().unwrap();
    // Permissions no token can be given now, as one stored before may hold them.
    let older = [
        (Subject::Refs, Level::Write),
        (Subject::Webhooks, Level::Read),
        (Subject::Members, Level::Write),
    ];
    stored_holding(env.ctx.backend().as_ref(), &env.ctx.cipher, &token.uid, &older).await;
    let token = env.tokens().await.remove(0);

    let shown = as_shown(&env.page(&format!("?edit={}", token.uid)).await, "edit-token");
    let fields: Vec<_> = shown
        .iter()
        // The session adds its own CSRF token.
        .filter(|(name, _)| name != "csrf")
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let html = env.post(&fields).await;

    assert!(html.contains("flash-ok"), "{html}");
    let stored = env.tokens().await.remove(0);
    assert_eq!((stored.api, stored.namespaces), (token.api, token.namespaces));
    let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    assert!(trail.iter().all(|entry| entry.action != "pat.edit"));
}

#[tokio::test]
async fn a_permission_no_request_uses_can_be_taken_off_and_not_given_back() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let create = [
        ("pat_action", "create"),
        ("label", "agent"),
        ("kind", "api"),
        ("permission:contents", "contents:read"),
        ("place_access:alice", "auto"),
        ("reauth", PASSWORD),
    ];
    let forged = [&create[..], &[("permission:members", "members:read")]].concat();
    for preview in [&[][..], &[("preview", "summary")]] {
        let html = env.post(&[&forged[..], preview].concat()).await;
        assert!(html.contains("members:read can"), "{html}");
    }
    assert!(env.tokens().await.is_empty());

    env.post(&create).await;
    let uid = env.tokens().await.remove(0).uid;
    let older = [(Subject::Members, Level::Write), (Subject::Refs, Level::Write)];
    stored_holding(env.ctx.backend().as_ref(), &env.ctx.cipher, &uid, &older).await;

    let edit = format!("?edit={uid}");
    let page = env.page(&edit).await;
    assert!(page.contains(r#"<option value="members:write" selected>"#), "{page}");
    assert!(!page.contains(r#"<option value="members:read""#), "{page}");
    let mut fields = as_shown(&page, "edit-token");
    fields.retain(|(name, _)| !["csrf", "reauth", "permission:members"].contains(&name.as_str()));
    fields.push(("reauth".to_string(), PASSWORD.to_string()));
    let fields: Vec<_> = fields
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let html = env.post(&fields).await;
    assert!(html.contains("flash-ok"), "{html}");
    let levels = env.tokens().await.remove(0).api.unwrap().permissions;
    let expected = BTreeMap::from([(Subject::Contents, Level::Read), (Subject::Refs, Level::Write)]);
    assert_eq!(levels, expected);
    assert!(!env.page(&edit).await.contains(r#"<option value="members:"#));

    let again = [&fields[..], &[("permission:members", "members:write")]].concat();
    let html = env.post(&again).await;
    assert!(html.contains("members:write can"), "{html}");
    assert_eq!(env.tokens().await.remove(0).api.unwrap().permissions, expected);
}

#[tokio::test]
async fn a_token_over_a_group_is_made_with_the_ceiling_its_permissions_need() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let team = group_of(&env.ctx, &env.uid, "team", None).await;
    let fields = [
        ("pat_action", "create"),
        ("label", "agent"),
        ("kind", "api"),
        ("permission:contents", "contents:write"),
        ("place_access:team", "auto"),
        ("reauth", PASSWORD),
    ];

    let summary = env.post(&[&fields[..], &[("preview", "summary")]].concat()).await;
    assert!(summary.contains("those created later included"), "{summary}");
    assert!(summary.contains("<code>team</code>: read and write"), "{summary}");
    assert!(summary.contains("with your password or a 2FA code"), "{summary}");
    assert!(summary.contains("Class of the token: normal"), "{summary}");
    assert!(env.tokens().await.is_empty());

    let html = env.post(&fields).await;
    assert!(html.contains("flash-ok"), "{html}");
    let stored = env.tokens().await.remove(0);
    assert_eq!(stored.namespaces, BTreeMap::from([(team.uid, Permission::Developer)]));
    assert!(html.contains("all of team"), "{html}");

    let page = env.page("").await;
    let places = between(&page, r#"<fieldset class="wide pat-places">"#, "</fieldset>");
    assert!(places.contains("repositories created later"), "{places}");
}

#[tokio::test]
async fn a_token_shown_confidential_issues_is_told_apart_and_reaches_what_they_need() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let fields = [
        ("pat_action", "create"),
        ("label", "triage"),
        ("kind", "api"),
        ("permission:issues", "issues:read"),
        ("permission:confidential_issues", "confidential_issues:read"),
        ("place_access:alice", "auto"),
        ("reauth", PASSWORD),
    ];
    let summary = env.post(&[&fields[..], &[("preview", "summary")]].concat()).await;
    assert!(summary.contains("Class of the token: sensitive"), "{summary}");
    assert!(summary.contains("sees confidential issues"), "{summary}");

    let html = env.post(&fields).await;
    assert!(html.contains("flash-ok"), "{html}");
    let stored = env.tokens().await.remove(0);
    assert_eq!(
        stored.namespaces,
        BTreeMap::from([(env.uid.clone(), Permission::Developer)])
    );
    let levels = BTreeMap::from([
        (Subject::Issues, Level::Read),
        (Subject::ConfidentialIssues, Level::Read),
    ]);
    assert_eq!(stored.api.unwrap().permissions, levels);
}

#[tokio::test]
async fn what_no_control_offers_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    for (fields, answer) in [
        (
            &[("permission:contents", "admin_users:write")][..],
            "invalid permission",
        ),
        (&[("permission:contents", "contents:admin")], "invalid permission"),
        (
            &[("permission:admin_users", "admin_users:write")],
            "only an instance admin",
        ),
        (
            &[("permission:repo", "repo:create"), ("create_in", "instance")],
            "only an instance admin",
        ),
        (&[("permission:repo", "repo:create")], "choose where"),
        (&[("permission:groups", "groups:read")], "choose which ones"),
        (
            &[("permission:groups", "groups:read"), ("groups_at:alice", "1")],
            "you are in no group",
        ),
        (
            &[
                ("permission:contents", "contents:read"),
                ("place_access:nobody", "read"),
            ],
            "you are in no namespace",
        ),
        (&[("place_access:alice", "auto")], "git token has no permissions"),
    ] {
        let kind = if fields.iter().any(|(name, _)| name.starts_with("permission:")) {
            "api"
        } else {
            "git"
        };
        let mut all = vec![
            ("pat_action", "create"),
            ("label", "no"),
            ("kind", kind),
            ("reauth", PASSWORD),
        ];
        all.extend_from_slice(fields);
        let html = env.post(&all).await;
        let flash = between(&html, "flash-err", "</p>");
        assert!(flash.contains(answer), "{fields:?}: {flash}");
    }
    assert!(env.tokens().await.is_empty());
}
