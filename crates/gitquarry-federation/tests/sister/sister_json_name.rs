//! The bans of a sister named like the key of an entry, on a store that hides nested keys
//! as MinIO does, where `s3db` refuses to write below such a key.

use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister::{self, BanAction, BanEventWire};
use gitquarry_test_support::cipher;
use gitquarry_test_support::fake_s3::FakeS3;
use s3db::{BackendConfig, Entity, list_all_keys};

fn event(peer_name: &str, action: BanAction) -> BanEventWire {
    BanEventWire {
        peer_name: peer_name.to_string(),
        git_base_url: "https://spam.example".to_string(),
        web_base_url: None,
        action,
        reason: Some("abuse".to_string()),
        banned_by: "bob".to_string(),
        banned_at: None,
    }
}

#[tokio::test]
async fn the_bans_of_a_sister_named_in_json_are_stored_and_counted_on_minio_as_elsewhere() {
    for sister in ["acme", "acme.json"] {
        for on_minio in [false, true] {
            let bucket = FakeS3::start().await;
            if on_minio {
                bucket.hide_nested_keys();
            }
            let backend = gitquarry_config::open_bucket(&BackendConfig::S3(bucket.params())).unwrap();
            let (backend, cipher) = (backend.as_ref(), cipher());
            let apply = async |peer: &str, action| {
                sister::apply_ban_event(backend, &cipher, sister, &event(peer, action))
                    .await
                    .unwrap_or_else(|e| panic!("{sister} on_minio={on_minio}: {e:#}"));
            };
            let counted = async || {
                let keys = list_all_keys(backend, ".conf/index/sister-bans/").await;
                keys.unwrap().len()
            };

            apply("spam", BanAction::Ban).await;
            apply("spam.json", BanAction::Ban).await;
            for peer in ["spam", "spam.json"] {
                let (stored, _) = Peer::get(backend, &cipher, peer).await.unwrap();
                assert!(stored.unwrap().banned, "{sister} on_minio={on_minio}");
            }
            assert_eq!(counted().await, 2, "{sister} on_minio={on_minio}");

            apply("spam", BanAction::Unban).await;
            assert_eq!(counted().await, 1, "{sister} on_minio={on_minio}");
        }
    }
}
