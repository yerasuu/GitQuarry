//! `/_account/tokens` over a bucket that loses the answer to a token's delete:
//! the token may be gone, and no retry would find it to report it (#1390).

use axum::body::Body;
use axum::http::Request;
use gitquarry_federation::domain::token;
use gitquarry_federation::entities::AccessToken;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::Uid;
use s3db::{Backend, Cas, DeleteOutcome, Entity};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The bucket it wraps, which deletes `key` and fails to say so. From then on
/// `key` can't be read either if `goes_down`.
#[derive(Debug)]
struct LosesAnswer {
    inner: Arc<dyn Backend>,
    key: String,
    goes_down: bool,
    is_lost: AtomicBool,
}

#[async_trait::async_trait]
impl Backend for LosesAnswer {
    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        let deleted = self.inner.delete_cas(key, expected_etag).await?;
        if key == self.key {
            self.is_lost.store(true, Ordering::SeqCst);
            anyhow::bail!("connection reset (test)");
        }
        Ok(deleted)
    }
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        let is_down = self.goes_down && self.is_lost.load(Ordering::SeqCst);
        anyhow::ensure!(!(is_down && key == self.key), "bucket unreadable (test)");
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn a_revocation_the_bucket_never_confirms_is_reported_for_the_audit_trail() {
    for (goes_down, action, detail) in [
        (false, "federation_token.revoke", "owner=alice"),
        (
            true,
            "federation_token.unconfirmed",
            "action=revoke, owner=alice, no answer from the bucket",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let state = federation_state(dir.path(), "http://127.0.0.1:1");
        let repos = BTreeSet::from([Uid::new()]);
        let created = token::create(
            state.backend.as_ref(),
            &state.cipher,
            &gitquarry_test_support::token_owner("alice"),
            "ci",
            repos,
            false,
            None,
        )
        .await;
        let uid = created.unwrap().unwrap().0.uid;
        let state = Arc::new(FederationState {
            backend: Arc::new(LosesAnswer {
                inner: Arc::clone(&state.backend),
                key: AccessToken::COLLECTION.key(uid.as_str()).unwrap(),
                goes_down,
                is_lost: AtomicBool::new(false),
            }),
            ..Arc::unwrap_or_clone(state)
        });
        let req = Request::post("/_account/tokens")
            .header("x-gitquarry-user", "alice")
            .header("x-gitquarry-user-uid", "alice-uid")
            .header("x-gitquarry-csrf", "tok")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("action=revoke&uid={uid}")))
            .unwrap();

        let mut page = send(&router(state), req).await;

        let note = gitquarry_wire::take_audit(&mut page.headers).unwrap_or_else(|| panic!("{action}: {}", page.body));
        assert_eq!(
            (note.action.as_str(), note.target.as_str(), note.detail.as_deref()),
            (action, uid.as_str(), Some(detail))
        );
    }
}
