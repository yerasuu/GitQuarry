//! A command that deletes a credential from a bucket that loses the answer: it
//! fails, but the credential is gone, and no retry finds it to audit it (#1390).

use crate::instance::{Instance, PASSPHRASE};
use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::audit;
use gitquarry_federation::entities::{AccessToken, TokenOwner};
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::private_file::write_private;
use s3db::Entity;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

/// The configs of an instance over `endpoint` and of its federation, which the
/// command alone reads.
fn configured(dir: &Path, endpoint: &FakeS3) -> Instance {
    let bucket = format!(
        "driver = \"s3\"\nbucket = \"bucket\"\nregion = \"us-east-1\"\nendpoint_url = {:?}\naccess_key_id = \"id\"\n\
         secret_access_key = \"secret\"\npath_style = true\nallow_insecure_http = true\npassphrase = {PASSPHRASE:?}\n",
        endpoint.params().endpoint_url.unwrap()
    );
    let instance = Instance {
        root: dir.to_path_buf(),
    };
    // A retry would find the token gone, and take that for the answer.
    let core = format!(
        "[buckets.main]\n{bucket}[buckets.main.resilience]\nmax_retries = 0\nlocal_dir = {:?}\n",
        dir.join("local").to_string_lossy()
    );
    write_private(instance.config(), core).unwrap();
    let federation = format!(
        "{bucket}instance_name = \"node\"\nlisten = \"127.0.0.1:1\"\n\
         core_internal_url = \"http://127.0.0.1:1/_internal\"\ninternal_token = \"unused\"\n"
    );
    write_private(dir.join("gitquarry-federation.toml"), federation).unwrap();
    instance
}

/// The command runs while the endpoint answers it from another thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_federation_token_revoked_without_an_answer_from_the_bucket_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let instance = configured(dir.path(), &endpoint);
    let ctx = endpoint.serve(gitquarry_test_support::ctx(dir.path()));
    let cipher = bootstrap::get_or_create_cipher(ctx.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    let ctx = AppContext {
        cipher: Arc::new(cipher),
        ..ctx
    };
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await;
    let repos = BTreeSet::from([gitquarry_wire::Uid::new()]);
    let owner = TokenOwner {
        username: alice.username,
        uid: alice.uid,
    };
    let created = gitquarry_federation::domain::token::create(
        ctx.backend.as_ref(),
        &ctx.cipher,
        &owner,
        "ci",
        repos,
        false,
        None,
    );
    let uid = created.await.unwrap().unwrap().0.uid;

    // On an endpoint without conditional deletes, a delete is a `PUT` of a marker.
    endpoint.lose_put_reply_at(AccessToken::COLLECTION.key(uid.as_str()).unwrap());
    let error = instance.refused(&["federation", "token", "revoke", uid.as_str(), "--user", "alice"], "");

    let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    let trail: Vec<_> = entries
        .iter()
        .filter(|e| e.action.starts_with("federation_token."))
        .map(|e| (e.action.as_str(), e.target.as_str(), e.detail.as_deref()))
        .collect();
    assert_eq!(
        trail,
        [("federation_token.revoke", uid.as_str(), Some("owner=alice"))],
        "{error}"
    );
}
