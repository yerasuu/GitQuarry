//! A merge, from the web UI and through `/_api/v1`, whose client leaves once
//! the target branch has moved: it is still announced, recorded on the merge
//! request and audited.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::domain::{merge_request, repo};
use gitquarry_core::events::{MergeRequestAction, RepoEvent};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::merge_requests::MrStatus;
use gitquarry_i18n::Locale;
use gitquarry_test_support::leaving_client::{HeldWrite, Post};
use gitquarry_test_support::{Session, Work, ctx, git, user};
use std::collections::BTreeMap;
use std::sync::{Arc, mpsc};

enum Client {
    Browser,
    Api,
}

/// Admin `alice` merges `feature` into `main` as `client` and leaves while the
/// repo's last push is stamped, the first write after the branch has moved.
async fn leave(client: Client) {
    let dir = tempfile::tempdir().unwrap();
    let base = ctx(dir.path());
    let held = HeldWrite::over(Arc::clone(&base.backend));
    let ctx = Arc::new(AppContext {
        backend: held.clone(),
        ..base
    });
    user(&ctx, "alice", true).await;
    let proj = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let _ = repo::set_permission(&ctx, &proj.uid, "alice", Some(Permission::Owner), Locale::En)
        .await
        .unwrap();
    let work = Work::new().await;
    let before = work.commit(&[("f.txt", "one\n")], "first").await;
    git(work.path(), &["switch", "-q", "-c", "feature"]).await;
    work.commit(&[("f.txt", "two\n")], "second").await;
    work.push(&proj, "refs/heads/main").await;
    let new = merge_request::NewMergeRequest {
        source_repo: &proj.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "",
        author: "alice",
    };
    merge_request::create(&ctx, &proj, new, Locale::En).await.unwrap();
    let (events, raised) = mpsc::channel();
    let events = std::sync::Mutex::new(events);
    ctx.events.register(Arc::new(move |event| {
        let _ = events.lock().unwrap().send(event);
    }));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));

    let (path, headers, body) = match client {
        Client::Browser => {
            let alice = Session::login(&app, "alice").await;
            let body = form_urlencoded::Serializer::new(String::new())
                .append_pair("csrf", &alice.csrf)
                .append_pair("repo_uid", proj.uid.as_str())
                .append_pair("number", "1")
                .finish();
            let form = "application/x-www-form-urlencoded".to_string();
            let headers = [("cookie", alice.cookie), ("content-type", form)];
            ("/_merges/merge/team/proj".to_string(), headers, body)
        }
        Client::Api => {
            let (alice, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
                .await
                .unwrap();
            let grant = ApiGrant {
                scopes: [ApiScope::RepoWrite, ApiScope::RepoMerge].into(),
                paths: BTreeMap::new(),
            };
            let repos = BTreeMap::from([(proj.uid.clone(), Permission::Owner)]);
            let (_, secret) = pat::create_api(&ctx, &alice.unwrap().uid, "agent", repos, grant, Lifetime::Default)
                .await
                .unwrap()
                .unwrap();
            let json = "application/json".to_string();
            let headers = [("authorization", format!("Bearer {secret}")), ("content-type", json)];
            (
                format!("/_api/v1/repos/{}/merges/1/merge", proj.uid),
                headers,
                "{}".to_string(),
            )
        }
    };
    let post = Post {
        path: &path,
        headers: &headers.each_ref().map(|(name, value)| (*name, value.as_str())),
        body,
    };

    held.leave_during(&ctx, app, "/config.json", post).await;

    let (manifest, _) = proj.remote.get_manifest().await.unwrap();
    let merged = manifest.refs["refs/heads/main"].clone();
    assert_ne!(merged, before, "left before the merge landed");
    let raised: Vec<_> = raised.try_iter().collect();
    assert!(
        raised.iter().any(|event| matches!(
            event,
            RepoEvent::Push { refs, .. } if refs[0].new.as_ref() == Some(&merged)
        )),
        "no push event: {raised:?}"
    );
    assert!(
        raised.iter().any(|event| matches!(
            event,
            RepoEvent::MergeRequest {
                action: MergeRequestAction::Merged,
                ..
            }
        )),
        "no merge event: {raised:?}"
    );
    let mr = merge_request::get(&ctx, &proj, 1).await.unwrap().unwrap();
    assert_eq!(mr.status, MrStatus::Merged);
    assert_eq!(mr.merge_commit_sha, Some(merged));
    let audited = audit::list_recent_for(&ctx.backend(), &ctx.cipher, "team/proj!1")
        .await
        .unwrap();
    assert!(
        audited
            .iter()
            .any(|e| e.action == "merge_request.merge" && e.actor == "alice"),
        "the merge has no audit entry"
    );
}

#[tokio::test]
async fn a_merge_in_the_web_ui_is_finished_after_its_browser_left() {
    leave(Client::Browser).await;
}

#[tokio::test]
async fn a_merge_through_the_api_is_finished_after_its_client_left() {
    leave(Client::Api).await;
}
