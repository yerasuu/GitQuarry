//! A creation or deletion on `/_users` whose browser leaves half-way: the
//! federation tokens it revoked are audited all the same, since no retry finds
//! them again.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::storage::audit;
use gitquarry_test_support::leaving_client::{HeldWrite, Post};
use gitquarry_test_support::undeletable::refusing_deletes;
use gitquarry_test_support::{PASSWORD, Session, ctx, user};
use std::sync::Arc;

/// `ctx` over `held`.
fn over(held: &Arc<HeldWrite>, ctx: AppContext) -> AppContext {
    AppContext {
        backend: held.clone(),
        ..ctx
    }
}

/// Admin `carol` posts `action` on `alice`, who has the token `t1`, and leaves
/// while a key ending in `suffix` is written. Then only the revocation of `t1`
/// and `also` are in the trail.
async fn leave(ctx: Arc<AppContext>, held: &HeldWrite, action: &str, suffix: &'static str, also: &[&str]) {
    let token = serde_json::json!({ "uid": "t1", "owner": "alice", "token_hash": "0".repeat(64) });
    let _ = s3db::Collection::new(".conf/tokens")
        .without_history()
        .put(ctx.backend().as_ref(), &ctx.cipher, "t1", &token, None)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let carol = Session::login(&app, "carol").await;
    let post = Post {
        path: "/_users",
        headers: &[
            ("cookie", &carol.cookie),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
        body: format!(
            "csrf={}&user_action={action}&username=alice&reauth={PASSWORD}",
            carol.csrf
        ),
    };

    held.leave_during(&ctx, app, suffix, post).await;

    let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    let mut trail: Vec<_> = entries
        .iter()
        .map(|e| format!("{} {} {}", e.actor, e.action, e.target))
        .collect();
    trail.sort();
    let mut expected = vec!["carol federation_token.revoke t1"];
    expected.extend_from_slice(also);
    assert_eq!(trail, expected);
}

#[tokio::test]
async fn a_creation_whose_browser_left_audits_the_tokens_it_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let base = ctx(dir.path());
    let held = HeldWrite::over(Arc::clone(&base.backend));
    let ctx = Arc::new(over(&held, base));
    user(&ctx, "carol", true).await;

    let created = ["carol user.add_user alice"];
    leave(Arc::clone(&ctx), &held, "add_user", "users/alice.json", &created).await;

    let (alice, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    assert!(alice.is_some());
}

/// The first write of the deletion is the audit entry itself, whose key is random.
#[tokio::test]
async fn a_failed_deletion_whose_browser_left_audits_the_tokens_it_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let base = ctx(dir.path());
    let held = HeldWrite::over(Arc::clone(&base.backend));
    let ctx = Arc::new(refusing_deletes(over(&held, base), ".conf/users/alice.json"));
    user(&ctx, "carol", true).await;
    user(&ctx, "alice", false).await;

    leave(ctx, &held, "delete_user", "", &[]).await;
}
