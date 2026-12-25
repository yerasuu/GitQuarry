//! `ExternalReleaseLink` round-trips, hex keying and the CAS merge loop
//! (task #517, plan M4).

use gitquarry_core::storage::uid::Uid;
use gitquarry_mirror_external::access::OnDiverge;
use gitquarry_mirror_external::divergence::Side;
use gitquarry_mirror_external::release_link::{
    ExternalReleaseAsset, ExternalReleaseLink, OverwrittenRelease, delete_release_link, get_release_link, link_key,
    list_release_links, merge_release_link, put_release_link,
};
use gitquarry_test_support::{backend, cipher};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Barrier};

fn uid() -> Uid {
    Uid::from("team/proj".to_string())
}

fn sample(tag: &str) -> ExternalReleaseLink {
    ExternalReleaseLink {
        tag: tag.to_string(),
        remote_id: "12345".to_string(),
        local_digest: "d-local".to_string(),
        remote_digest: "d-remote".to_string(),
        assets: BTreeMap::from([(
            "pkg.tar.gz".to_string(),
            ExternalReleaseAsset {
                remote_id: "9".to_string(),
                sha256: "abc".to_string(),
                size: 5,
                ..ExternalReleaseAsset::default()
            },
        )]),
        last_error: None,
        attempts: 0,
        retry_after: 0,
        remote_is_copy: true,
        remote_draft: Some(true),
        overwritten: vec![OverwrittenRelease {
            side: Side::Remote,
            title: "Before".to_string(),
            notes: "old notes".to_string(),
            draft: false,
            prerelease: true,
            remote_id: "12345".to_string(),
            overwritten_at: "2026-12-22T10:00:00Z".to_string(),
            policy: OnDiverge::LocalWins,
        }],
    }
}

#[tokio::test]
async fn link_round_trips_and_keys_are_hex_of_the_tag() {
    let dir = tempfile::tempdir().unwrap();
    let b = backend(dir.path());
    let backend = b.as_ref();
    let c = cipher();
    let (cipher, uid) = (&c, uid());

    assert_eq!(link_key("v1"), "7631");
    // A slash-bearing tag is one key, not a nested prefix.
    assert!(!link_key("v1/rc1").contains('/'));

    let _ = put_release_link(backend, cipher, &uid, "m1", &sample("v1/rc1"), None)
        .await
        .unwrap();
    let (link, etag) = get_release_link(backend, cipher, &uid, "m1", "v1/rc1").await.unwrap();
    assert_eq!(link, Some(sample("v1/rc1")));
    assert!(etag.is_some());

    // CAS guard honoured.
    let (_, etag) = get_release_link(backend, cipher, &uid, "m1", "v1/rc1").await.unwrap();
    let clash = put_release_link(backend, cipher, &uid, "m1", &sample("other"), etag.as_deref())
        .await
        .unwrap();
    assert!(matches!(clash, gitquarry_core::storage::Cas::Conflict));

    let listed = list_release_links(backend, cipher, &uid, "m1").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].tag, "v1/rc1");
}

#[tokio::test]
async fn merge_creates_and_accumulates_under_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let b = backend(dir.path());
    let backend = b.as_ref();
    let c = cipher();
    let (cipher, uid) = (&c, uid());

    // Creates on first merge (no prior link).
    merge_release_link(backend, cipher, &uid, "m1", "v2", |l| {
        l.remote_id = "7".to_string();
        l.remote_digest = "dr".to_string();
    })
    .await
    .unwrap();
    let (link, _) = get_release_link(backend, cipher, &uid, "m1", "v2").await.unwrap();
    assert_eq!(link.map(|l| l.remote_id), Some("7".to_string()));

    // A second merge keeps what the first wrote.
    merge_release_link(backend, cipher, &uid, "m1", "v2", |l| {
        l.local_digest = "dl".to_string();
    })
    .await
    .unwrap();
    let (link, _) = get_release_link(backend, cipher, &uid, "m1", "v2").await.unwrap();
    let link = link.unwrap();
    assert_eq!(link.remote_id, "7");
    assert_eq!(link.local_digest, "dl");
}

/// Both writers read the link before either writes it, so one of them always
/// loses the CAS and has to apply its change again over the other's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_writers_at_once_both_keep_their_change() {
    let dir = tempfile::tempdir().unwrap();
    let b = backend(dir.path());
    let _ = put_release_link(b.as_ref(), &cipher(), &uid(), "m1", &sample("v1"), None)
        .await
        .unwrap();
    let read = Arc::new(Barrier::new(2));
    let applied = Arc::new(AtomicU32::new(0));
    let writers: Vec<_> = ["a.bin", "b.bin"]
        .into_iter()
        .map(|name| {
            let (b, read, applied) = (Arc::clone(&b), Arc::clone(&read), Arc::clone(&applied));
            tokio::spawn(async move {
                let first = AtomicBool::new(true);
                merge_release_link(b.as_ref(), &cipher(), &uid(), "m1", "v1", |l| {
                    applied.fetch_add(1, Ordering::SeqCst);
                    l.assets.insert(name.to_string(), ExternalReleaseAsset::default());
                    if first.swap(false, Ordering::SeqCst) {
                        read.wait();
                    }
                })
                .await
            })
        })
        .collect();
    for writer in writers {
        writer.await.unwrap().unwrap();
    }

    let (link, _) = get_release_link(b.as_ref(), &cipher(), &uid(), "m1", "v1")
        .await
        .unwrap();
    let link = link.unwrap();
    let names: Vec<_> = link.assets.keys().map(String::as_str).collect();
    assert_eq!(names, ["a.bin", "b.bin", "pkg.tar.gz"]);
    assert_eq!(link.remote_id, "12345");
    assert_eq!(applied.load(Ordering::SeqCst), 3, "no writer lost the race");
}

#[tokio::test]
async fn delete_removes_the_tombstone_only() {
    let dir = tempfile::tempdir().unwrap();
    let b = backend(dir.path());
    let backend = b.as_ref();
    let c = cipher();
    let (cipher, uid) = (&c, uid());

    let _ = put_release_link(backend, cipher, &uid, "m1", &sample("v3"), None)
        .await
        .unwrap();
    delete_release_link(backend, cipher, &uid, "m1", "v3").await.unwrap();
    let (gone, _) = get_release_link(backend, cipher, &uid, "m1", "v3").await.unwrap();
    assert!(gone.is_none());
}

#[test]
fn a_record_stored_with_the_old_etag_key_still_loads() {
    let stored = r#"{"tag":"v1","remote_id":"7","etag":"W/\"1\"","attempts":2}"#;
    let link: ExternalReleaseLink = serde_json::from_str(stored).unwrap();
    assert_eq!((link.remote_id.as_str(), link.attempts), ("7", 2));
    assert!(!serde_json::to_string(&link).unwrap().contains("etag"));
}

#[tokio::test]
async fn a_link_the_bucket_keeps_is_not_reported_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let b = gitquarry_test_support::undeletable::Undeletable::over(backend(dir.path()), "repos/");
    let backend = b.as_ref();
    let c = cipher();
    let (cipher, uid) = (&c, uid());
    let _ = put_release_link(backend, cipher, &uid, "m1", &sample("v3"), None)
        .await
        .unwrap();

    assert!(delete_release_link(backend, cipher, &uid, "m1", "v3").await.is_err());

    let (kept, _) = get_release_link(backend, cipher, &uid, "m1", "v3").await.unwrap();
    assert!(kept.is_some());
}
