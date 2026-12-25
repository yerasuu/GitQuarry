//! A repo's mirrors with two servers on one bucket, as during a blue-green
//! deploy (#316): only one of them syncs a given repo at a time.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::uid::Uid;
use gitquarry_mirror_external::divergence::{DiffLimits, MirrorRefName, Pins, Side};
use gitquarry_mirror_external::engine::{SyncTrigger, sync_one_mirror_now, sync_repo_mirrors};
use gitquarry_mirror_external::force::{
    ForceConfirmation, ForceDirection, ForceRequest, ForceRestoreRequest, apply_force, restore_overwritten,
};
use gitquarry_mirror_external::publish::PublishMirror;
use gitquarry_mirror_external::publish::run::publish_mirror_now;
use gitquarry_mirror_external::{access, domain};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

/// Two instances over one bucket, each with its own local directories.
fn two_instances(root: &Path) -> (Arc<AppContext>, Arc<AppContext>) {
    let blue = gitquarry_test_support::ctx(&root.join("blue"));
    let green = AppContext {
        backend: Arc::clone(&blue.backend),
        ..gitquarry_test_support::ctx(&root.join("green"))
    };
    (Arc::new(blue), Arc::new(green))
}

/// A repo with one enabled mirror at `forge`, which takes every request and
/// never answers: a sync that reaches it stays there.
async fn mirrored_repo(ctx: &AppContext, forge: &TcpListener) -> Uid {
    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.push("http://127.0.0.1".to_string());
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let repo = gitquarry_test_support::repo(ctx, "alice/source").await;
    let port = forge.local_addr().unwrap().port();
    domain::create(
        ctx,
        &repo.uid,
        access::ExternalMirror {
            remote_url: format!("http://127.0.0.1:{port}/acme/target.git"),
            token: gitquarry_mirror_external::publish::MirrorToken::new("t".to_string()),
            enabled: true,
            direction: access::SyncDirection::PushOnly,
            label: "target".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    repo.uid
}

fn resolved(ctx: &AppContext, uid: &Uid) -> ResolvedRepo {
    ResolvedRepo {
        remote: ctx.remote_for_uid(uid),
        uid: uid.clone(),
    }
}

/// The connection of a sync that got as far as asking the forge.
async fn reached(forge: &TcpListener) -> TcpStream {
    let (mut conn, _) = tokio::time::timeout(Duration::from_secs(60), forge.accept())
        .await
        .expect("no sync reached the forge")
        .unwrap();
    assert!(
        conn.read(&mut [0; 1024]).await.unwrap() > 0,
        "git closed without a request"
    );
    conn
}

async fn nobody_reaches(forge: &TcpListener) -> bool {
    tokio::time::timeout(Duration::from_secs(2), forge.accept())
        .await
        .is_err()
}

fn sweep(ctx: &Arc<AppContext>, uid: &Uid) -> tokio::task::JoinHandle<()> {
    let (ctx, uid) = (Arc::clone(ctx), uid.clone());
    tokio::spawn(async move {
        let _ = sync_repo_mirrors(&ctx, &resolved(&ctx, &uid), SyncTrigger::Sweep).await;
    })
}

#[tokio::test]
async fn a_repo_being_synced_by_one_instance_is_left_alone_by_the_other() {
    let root = tempfile::tempdir().unwrap();
    let (blue, green) = two_instances(root.path());
    let forge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uid = mirrored_repo(&blue, &forge).await;

    let by_blue = sweep(&blue, &uid);
    let _held = reached(&forge).await;

    let green_repo = resolved(&green, &uid);
    for trigger in [SyncTrigger::Sweep, SyncTrigger::PreServe] {
        let by_green = sync_repo_mirrors(&green, &green_repo, trigger);
        tokio::time::timeout(Duration::from_secs(20), by_green)
            .await
            .unwrap_or_else(|_| panic!("the second instance's {trigger:?} did not step aside"))
            .unwrap();
    }
    assert!(nobody_reaches(&forge).await, "both instances synced the repo at once");

    // Once the first is done with the repo, it is anybody's again.
    by_blue.abort();
    let _ = by_blue.await;
    let retried = async {
        loop {
            let _ = sync_repo_mirrors(&green, &green_repo, SyncTrigger::Sweep).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    tokio::select! {
        _conn = reached(&forge) => {}
        () = retried => {}
    }
}

#[tokio::test]
async fn a_sync_somebody_asked_for_waits_and_then_says_another_instance_is_at_it() {
    let root = tempfile::tempdir().unwrap();
    let (blue, green) = two_instances(root.path());
    let forge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uid = mirrored_repo(&blue, &forge).await;
    let mirror = domain::list(&green, &uid).await.unwrap().remove(0);

    let _by_blue = sweep(&blue, &uid);
    let _held = reached(&forge).await;

    // From here only timers move: the wait for the other instance passes at once.
    tokio::time::pause();
    let green_repo = resolved(&green, &uid);
    let asked = sync_one_mirror_now(&green, &green_repo, &mirror);
    let refused = tokio::time::timeout(Duration::from_secs(600), asked)
        .await
        .expect("the sync asked for never gave up")
        .unwrap_err();
    assert!(refused.to_string().contains("another instance"), "{refused:#}");
}

#[tokio::test]
async fn an_instance_on_its_way_out_syncs_nothing_on_its_own() {
    let root = tempfile::tempdir().unwrap();
    let (blue, _green) = two_instances(root.path());
    let forge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uid = mirrored_repo(&blue, &forge).await;

    blue.shutdown.withdraw();
    for trigger in [SyncTrigger::Sweep, SyncTrigger::PreServe] {
        let repo = resolved(&blue, &uid);
        tokio::time::timeout(Duration::from_secs(20), sync_repo_mirrors(&blue, &repo, trigger))
            .await
            .unwrap_or_else(|_| panic!("a withdrawn instance started a {trigger:?}"))
            .unwrap();
    }
    assert!(nobody_reaches(&forge).await, "a withdrawn instance synced");
}

/// `gitquarry mirror sync` and `gitquarry publish-mirror publish` are a second
/// process on the bucket of a running server, and go through these two.
#[tokio::test]
async fn a_publish_somebody_asked_for_waits_for_the_other_instance_too() {
    let root = tempfile::tempdir().unwrap();
    let (blue, green) = two_instances(root.path());
    let forge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uid = mirrored_repo(&blue, &forge).await;

    let _by_blue = sweep(&blue, &uid);
    let _held = reached(&forge).await;

    tokio::time::pause();
    let green_repo = resolved(&green, &uid);
    let mirror = PublishMirror::default();
    let asked = publish_mirror_now(&green, &green_repo, &mirror);
    let refused = tokio::time::timeout(Duration::from_secs(600), asked)
        .await
        .expect("the publish asked for never gave up")
        .unwrap_err();
    assert!(refused.to_string().contains("another instance"), "{refused:#}");
}

/// `gitquarry mirror force` and `mirror restore-forced` rewrite a ref the
/// sweep of a running server may be syncing.
#[tokio::test]
async fn a_force_and_its_restore_wait_for_the_other_instance_too() {
    let root = tempfile::tempdir().unwrap();
    let (blue, green) = two_instances(root.path());
    let forge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uid = mirrored_repo(&blue, &forge).await;
    let mirror = domain::list(&green, &uid).await.unwrap().remove(0);

    let _by_blue = sweep(&blue, &uid);
    let _held = reached(&forge).await;

    tokio::time::pause();
    let green_repo = resolved(&green, &uid);
    let main: MirrorRefName = "refs/heads/main".parse().unwrap();
    let (local, remote) = ("a".repeat(40), "b".repeat(40));
    let request = ForceRequest {
        ref_name: &main,
        direction: ForceDirection::LocalWins,
        pins: Some(Pins {
            local: &local,
            remote: &remote,
        }),
        limits: DiffLimits::default(),
    };
    let confirmation = ForceConfirmation {
        typed_ref_name: main.as_str(),
        confirm_head: true,
    };
    let forced = apply_force(&green, &green_repo, &mirror, &request, confirmation, "alice");
    let refused = tokio::time::timeout(Duration::from_secs(600), forced)
        .await
        .expect("the force never gave up")
        .unwrap_err();
    assert!(refused.to_string().contains("another instance"), "{refused:#}");

    let request = ForceRestoreRequest {
        side: Side::Remote,
        ref_name: main.as_str(),
        overwritten_sha: &remote,
    };
    let restored = restore_overwritten(&green, &green_repo, &mirror, request, "alice");
    let refused = tokio::time::timeout(Duration::from_secs(600), restored)
        .await
        .expect("the restore never gave up")
        .unwrap_err();
    assert!(refused.to_string().contains("another instance"), "{refused:#}");
}
