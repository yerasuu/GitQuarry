//! An owner named like the key of an entry, on a store that hides nested keys as MinIO does.

use gitquarry_federation::access::list_tokens_for_owner;
use gitquarry_federation::domain::token::create;
use gitquarry_test_support::cipher;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_wire::Uid;
use s3db::BackendConfig;
use std::collections::BTreeSet;

async fn listed_for(owner: &str, on_minio: bool) -> usize {
    let bucket = FakeS3::start().await;
    if on_minio {
        bucket.hide_nested_keys();
    }
    let backend = gitquarry_config::open_bucket(&BackendConfig::S3(bucket.params())).unwrap();
    let repos = BTreeSet::from([Uid::new()]);
    create(
        backend.as_ref(),
        &cipher(),
        &gitquarry_test_support::token_owner(owner),
        "laptop",
        repos,
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let listed = list_tokens_for_owner(backend.as_ref(), &cipher(), &gitquarry_test_support::token_owner(owner)).await;
    listed.unwrap().len()
}

/// A token missing from this list is one its owner can't revoke.
#[tokio::test]
async fn the_tokens_of_a_name_in_json_are_listed_on_minio_as_elsewhere() {
    for owner in ["bob", "bob.json"] {
        for on_minio in [false, true] {
            assert_eq!(listed_for(owner, on_minio).await, 1, "{owner} on_minio={on_minio}");
        }
    }
}
