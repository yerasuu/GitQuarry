//! What was taken from a federation peer since the backup isn't given back by
//! restoring it. With real peers, so a change to that crate's record breaks the
//! test, not a restore.

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_peers::{PeerOutcome, RestoredPeer};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot::{self, RestoreReport};
use gitquarry_core::storage::{Backend, Cas, put_json};
use gitquarry_federation::access;
use gitquarry_federation::domain::peer;
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::validate::PeerTransport;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use s3db::Entity;
use std::sync::Arc;

const ACME: &str = ".conf/peers/acme.json";
const ACME_URL: &str = "https://acme.example";

struct Buckets {
    _dirs: [tempfile::TempDir; 2],
    live: Arc<dyn Backend>,
    backup: Arc<dyn Backend>,
}

fn acme(access_level: PeerAccessLevel) -> Peer {
    Peer {
        name: "acme".to_string(),
        web_base_url: ACME_URL.to_string(),
        git_base_url: ACME_URL.to_string(),
        linked_at: "then".to_string(),
        link_id: "first".to_string(),
        access_level,
        ..Peer::default()
    }
}

async fn ban(bucket: &dyn Backend) {
    let banned = peer::ban(bucket, &cipher(), "acme", "spam", "root", PeerTransport::AllowInsecure).await;
    assert!(banned.unwrap());
}

impl Buckets {
    /// With a replica and a snapshot of a live bucket where `held` is linked.
    async fn backed_up(held: &Peer) -> Self {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let [live, backup] = [backend(dirs[0].path()), backend(dirs[1].path())];
        let encryption = b"{\"salt\":\"test\"}".to_vec();
        let _ = live.put_cas(".conf/encryption.json", encryption, None).await.unwrap();
        let buckets = Buckets {
            _dirs: dirs,
            live,
            backup,
        };
        buckets.store(held).await;
        buckets.replicate().await;
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (live, backup, classes) = (&buckets.live, &buckets.backup, [Class::Entities]);
        snapshot::capture(live, &cipher(), backup, &cipher(), "s1", &classes, 2, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
        buckets
    }

    async fn replicate(&self) {
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (everything, keep) = (Selection::default(), ReplicaFloor::Keep);
        replica::sync(&self.live, &cipher(), &self.backup, everything, 2, keep, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
    }

    async fn store(&self, peer: &Peer) {
        let (_, etag) = Peer::get(self.live.as_ref(), &cipher(), &peer.name).await.unwrap();
        let stored = access::put_peer(self.live.as_ref(), &cipher(), peer, etag.as_deref()).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    }

    async fn acme(&self) -> Option<Peer> {
        Peer::get(self.live.as_ref(), &cipher(), "acme").await.unwrap().0
    }

    async fn restore(&self, mode: Mode) -> Vec<RestoredPeer> {
        let report = self.restore_to(self.live.as_ref(), mode).await;
        assert!(report.failures.is_empty(), "{report:?}");
        report.peers
    }

    async fn restore_to(&self, live: &dyn Backend, mode: Mode) -> RestoreReport {
        snapshot::restore(&self.backup, &cipher(), live, &cipher(), "s1", mode)
            .await
            .unwrap()
    }
}

/// Replaces what is stored at [`ACME`] with something that isn't a peer.
async fn damage(bucket: &dyn Backend) {
    let (_, etag) = bucket.get(ACME).await.unwrap();
    let stored = put_json(bucket, ACME, &["not", "a peer"], etag.as_deref(), &cipher()).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

fn told(outcome: PeerOutcome) -> Vec<RestoredPeer> {
    vec![RestoredPeer {
        name: "acme".to_string(),
        outcome,
    }]
}

#[tokio::test]
async fn a_peer_banned_since_the_backup_stays_banned() {
    let buckets = Buckets::backed_up(&acme(PeerAccessLevel::Full)).await;
    ban(buckets.live.as_ref()).await;

    for mode in [Mode::DryRun, Mode::Apply] {
        assert_eq!(buckets.restore(mode).await, told(PeerOutcome::KeptBan), "{mode:?}");
        let now = buckets.acme().await.unwrap();
        assert!(now.banned, "{mode:?}");
        assert_eq!(now.ban_reason.as_deref(), Some("spam"), "{mode:?}");
        assert_eq!(now.banned_by, "root", "{mode:?}");
    }
}

/// The name was given to another instance, which was then banned: the ban is of that
/// one.
#[tokio::test]
async fn a_ban_stays_on_the_instance_it_was_put_on() {
    let buckets = Buckets::backed_up(&acme(PeerAccessLevel::Full)).await;
    let other = Peer {
        web_base_url: "https://other.example".to_string(),
        link_id: "second".to_string(),
        ..acme(PeerAccessLevel::BrowseOnly)
    };
    buckets.store(&other).await;
    ban(buckets.live.as_ref()).await;

    assert_eq!(buckets.restore(Mode::Apply).await, told(PeerOutcome::KeptBan));

    let now = buckets.acme().await.unwrap();
    assert!(now.banned);
    assert_eq!(now.web_base_url, "https://other.example");
}

#[tokio::test]
async fn a_restored_peer_gets_the_lower_of_both_levels() {
    use PeerAccessLevel::{BrowseAndFork, BrowseOnly, Full};
    for (held, now, expected) in [
        (Full, BrowseOnly, BrowseOnly),
        (Full, BrowseAndFork, BrowseAndFork),
        (BrowseAndFork, Full, BrowseAndFork),
        (Full, Full, Full),
    ] {
        let case = format!("{held:?} in the backup, {now:?} now");
        let buckets = Buckets::backed_up(&acme(held)).await;
        let changed = Peer {
            linked_at: "later".to_string(),
            ..acme(now)
        };
        buckets.store(&changed).await;
        let expected_told = if expected == held {
            Vec::new()
        } else {
            told(PeerOutcome::KeptLevel)
        };

        assert_eq!(buckets.restore(Mode::DryRun).await, expected_told, "{case}");
        assert_eq!(buckets.acme().await.unwrap().linked_at, "later", "{case}");
        assert_eq!(buckets.restore(Mode::Apply).await, expected_told, "{case}");

        let restored = buckets.acme().await.unwrap();
        assert_eq!(restored.access_level, expected, "{case}");
        assert_eq!(restored.linked_at, "then", "{case}: the rest goes back");
    }
}

#[tokio::test]
async fn a_peer_banned_in_the_backup_comes_back_banned() {
    let held = Peer {
        banned: true,
        ban_reason: Some("old".to_string()),
        ..acme(PeerAccessLevel::Full)
    };
    for linked_now in [true, false] {
        let buckets = Buckets::backed_up(&held).await;
        let lifted = peer::unban(buckets.live.as_ref(), &cipher(), "acme", PeerTransport::AllowInsecure).await;
        assert!(lifted.unwrap());
        if !linked_now {
            assert!(peer::delete(buckets.live.as_ref(), &cipher(), "acme").await.unwrap());
        }

        assert_eq!(buckets.restore(Mode::Apply).await, [], "linked now: {linked_now}");

        let restored = buckets.acme().await.unwrap();
        assert!(restored.banned, "linked now: {linked_now}");
        assert_eq!(restored.ban_reason.as_deref(), Some("old"));
    }
}

#[tokio::test]
async fn a_peer_unlinked_since_the_backup_comes_back_only_to_browse() {
    for replicated in [true, false] {
        let buckets = Buckets::backed_up(&acme(PeerAccessLevel::Full)).await;
        if !replicated {
            assert_eq!(buckets.backup.delete(ACME).await.unwrap().confirmed, 1);
        }
        assert!(peer::delete(buckets.live.as_ref(), &cipher(), "acme").await.unwrap());

        let peers = buckets.restore(Mode::Apply).await;

        assert_eq!(peers, told(PeerOutcome::Gone), "replicated: {replicated}");
        let restored = buckets.acme().await.unwrap();
        assert_eq!(restored.access_level, PeerAccessLevel::BrowseOnly);
        assert!(!restored.banned);
    }
}

/// The replica was made after the ban, and is all that is left of it.
#[tokio::test]
async fn a_ban_that_only_the_replica_holds_comes_back() {
    for damaged in [true, false] {
        let buckets = Buckets::backed_up(&acme(PeerAccessLevel::Full)).await;
        ban(buckets.live.as_ref()).await;
        buckets.replicate().await;
        if damaged {
            damage(buckets.live.as_ref()).await;
        } else {
            assert_eq!(buckets.live.delete(ACME).await.unwrap().confirmed, 1);
        }

        let peers = buckets.restore(Mode::Apply).await;

        assert_eq!(peers, told(PeerOutcome::KeptBan), "damaged: {damaged}");
        let restored = buckets.acme().await.unwrap();
        assert!(restored.banned, "damaged: {damaged}");
        assert_eq!(restored.ban_reason.as_deref(), Some("spam"));
    }
}

#[tokio::test]
async fn a_peer_that_may_have_been_banned_comes_back_banned() {
    for damaged_live in [true, false] {
        let buckets = Buckets::backed_up(&acme(PeerAccessLevel::Full)).await;
        if damaged_live {
            damage(buckets.live.as_ref()).await;
        } else {
            assert_eq!(buckets.live.delete(ACME).await.unwrap().confirmed, 1);
            damage(buckets.backup.as_ref()).await;
        }

        let peers = buckets.restore(Mode::Apply).await;

        assert_eq!(peers, told(PeerOutcome::MaybeBanned), "damaged live: {damaged_live}");
        let restored = buckets.acme().await.unwrap();
        assert!(restored.banned && restored.banned_at.is_some());
        assert_eq!(restored.access_level, PeerAccessLevel::BrowseOnly);
        let reason = restored.ban_reason.unwrap();
        gitquarry_federation::validate::validate_ban_reason(&reason).unwrap();
    }
}

#[tokio::test]
async fn a_peer_banned_while_the_restore_runs_stays_banned() {
    let buckets = Buckets::backed_up(&acme(PeerAccessLevel::Full)).await;
    let live = Arc::clone(&buckets.live);
    let raced = Interrupted::new(Arc::clone(&buckets.live), Before::Put, ACME, async move {
        ban(live.as_ref()).await;
    });

    let report = buckets.restore_to(&raced, Mode::Apply).await;

    assert!(raced.happened().await);
    assert_eq!(report.peers, told(PeerOutcome::KeptBan));
    assert!(buckets.acme().await.unwrap().banned);
}

#[tokio::test]
async fn a_damaged_peer_in_the_backup_leaves_the_live_one_alone() {
    let buckets = Buckets::backed_up(&acme(PeerAccessLevel::Full)).await;
    let key = format!(".conf/backups/s1/{ACME}");
    let (_, etag) = buckets.backup.get(&key).await.unwrap();
    let damaged = put_json(buckets.backup.as_ref(), &key, &["no"], etag.as_deref(), &cipher()).await;
    assert_eq!(damaged.unwrap(), Cas::Ok);
    let before = buckets.live.get(ACME).await.unwrap();

    let report = buckets.restore_to(buckets.live.as_ref(), Mode::Apply).await;

    assert_eq!(report.failures.len(), 1, "{report:?}");
    assert!(report.failures[0].starts_with(ACME), "{report:?}");
    assert_eq!(buckets.live.get(ACME).await.unwrap(), before);
}

fn sister() -> Peer {
    Peer {
        sister_requested: true,
        sister_confirmed: true,
        sister_secret_hash: "old hash".to_string(),
        rate_limit_override: Some(9000),
        ..acme(PeerAccessLevel::Full)
    }
}

#[tokio::test]
async fn a_sister_relation_that_ended_and_a_lowered_limit_stay_so() {
    let buckets = Buckets::backed_up(&sister()).await;
    let now = Peer {
        rate_limit_override: Some(10),
        ..acme(PeerAccessLevel::Full)
    };
    buckets.store(&now).await;

    for mode in [Mode::DryRun, Mode::Apply] {
        assert_eq!(buckets.restore(mode).await, told(PeerOutcome::KeptLink), "{mode:?}");
    }

    let restored = buckets.acme().await.unwrap();
    assert!(!restored.sister_requested && !restored.sister_confirmed);
    assert_eq!(restored.sister_secret_hash, "");
    assert_eq!(restored.rate_limit_override, Some(10));
}

/// The name is another instance's now, or the same one's under another link.
#[tokio::test]
async fn a_peer_linked_anew_keeps_its_link() {
    let buckets = Buckets::backed_up(&sister()).await;
    let now = Peer {
        web_base_url: "https://other.example".to_string(),
        link_id: "second".to_string(),
        sister_requested: true,
        sister_confirmed: true,
        sister_secret_hash: "new hash".to_string(),
        ..acme(PeerAccessLevel::Full)
    };
    buckets.store(&now).await;

    assert_eq!(buckets.restore(Mode::Apply).await, told(PeerOutcome::KeptLink));

    let restored = buckets.acme().await.unwrap();
    assert_eq!(
        (restored.link_id, restored.web_base_url),
        (now.link_id, now.web_base_url)
    );
    assert!(restored.sister_confirmed);
    assert_eq!(restored.sister_secret_hash, "new hash");
    assert_eq!(restored.rate_limit_override, None, "the instance's own");
}

#[tokio::test]
async fn an_unlinked_sister_comes_back_as_a_new_link() {
    let buckets = Buckets::backed_up(&sister()).await;
    assert!(peer::delete(buckets.live.as_ref(), &cipher(), "acme").await.unwrap());

    assert_eq!(buckets.restore(Mode::Apply).await, told(PeerOutcome::Gone));

    let restored = buckets.acme().await.unwrap();
    assert!(!restored.sister_requested && !restored.sister_confirmed);
    assert_eq!(
        (restored.sister_secret_hash.as_str(), restored.rate_limit_override),
        ("", None)
    );
    assert!(!restored.link_id.is_empty() && restored.link_id != "first");
}
