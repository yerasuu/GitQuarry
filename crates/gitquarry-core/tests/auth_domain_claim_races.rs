//! Two accounts taking the same key or address at once: only one of them may
//! end up holding it, and the index has to lead to that one.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::User;
use gitquarry_core::storage::Cas;
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{account, ctx};
use std::sync::Arc;

const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBI0nMr+cSaXUL1TPRVN35CkOEigmuVzAYqDCPMHnCcO laptop";
const EMAIL: &str = "shared@example.com";
const ALICE: &str = ".conf/users/alice.json";

struct Lab {
    dir: tempfile::TempDir,
    calm: Arc<AppContext>,
}

impl Lab {
    /// A bucket with an account per name.
    async fn new(accounts: &[&str]) -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let calm = Arc::new(ctx(dir.path()));
        for name in accounts {
            account(&calm, name, None).await;
        }
        Lab { dir, calm }
    }

    /// The same bucket, where `action` happens right before the first `call`
    /// on `key`.
    fn interrupted(
        &self,
        call: Before,
        key: impl Into<String>,
        action: impl Future<Output = ()> + Send + 'static,
    ) -> (AppContext, Arc<Interrupted>) {
        self.over(Interrupted::new(Arc::clone(&self.calm.backend), call, key, action))
    }

    fn over(&self, bucket: Interrupted) -> (AppContext, Arc<Interrupted>) {
        let bucket = Arc::new(bucket);
        let ctx = AppContext {
            backend: Arc::clone(&bucket) as _,
            ..ctx(&self.dir.path().join("other"))
        };
        (ctx, bucket)
    }

    /// The bucket keys of the claims on ssh keys.
    async fn key_claims(&self) -> Vec<String> {
        let claims = self.calm.backend.list_prefix(".conf/index/pubkey/").await.unwrap();
        claims.into_iter().map(|(key, _size)| key).collect()
    }

    async fn only_key_claim(&self) -> String {
        let claims = self.key_claims().await;
        assert_eq!(claims.len(), 1, "{claims:?}");
        claims[0].clone()
    }

    async fn user(&self, name: &str) -> Option<User> {
        access::get_user(self.calm.backend.as_ref(), &self.calm.cipher, name)
            .await
            .unwrap()
            .0
    }

    /// `holder` has [`KEY`], ssh signs it in as them, and `other` hasn't it.
    async fn assert_key_is_only(&self, holder: &str, other: &str) {
        let fingerprint = access::key_fingerprint(KEY).unwrap();
        let found = access::resolve_by_fingerprint(self.calm.backend.as_ref(), &self.calm.cipher, &fingerprint)
            .await
            .unwrap();
        assert_eq!(found.map(|u| u.username).as_deref(), Some(holder));
        let others = self.user(other).await.map(|u| u.pubkeys).unwrap_or_default();
        assert!(others.is_empty(), "{other} still holds {others:?}");
    }
}

async fn add_key(ctx: &AppContext, name: &str) -> anyhow::Result<Cas> {
    user::add_pubkey(ctx, name, KEY, Locale::En).await
}

async fn add_email(ctx: &AppContext, name: &str) -> anyhow::Result<Cas> {
    user::add_secondary_email(ctx, name, EMAIL, Locale::En).await
}

/// bob's add runs whole between alice's claim and the write of her record.
#[tokio::test]
async fn a_key_two_accounts_add_at_once_stays_with_one() {
    let lab = Lab::new(&["alice", "bob"]).await;
    let bobs = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Put, ALICE, async move {
        assert_eq!(add_key(&bobs, "bob").await.unwrap(), Cas::Ok);
    });

    let added = add_key(&busy, "alice").await;

    assert!(bucket.happened().await);
    lab.assert_key_is_only("bob", "alice").await;
    assert!(added.is_err(), "{added:?}");
}

/// The other order: bob found alice without the key, and she stores it before
/// he takes her claim over.
#[tokio::test]
async fn a_claim_judged_stale_too_early_is_not_taken_over() {
    let lab = Lab::new(&["alice", "bob"]).await;
    let bucket = Arc::clone(&lab.calm.backend);
    let fingerprint = access::key_fingerprint(KEY).unwrap();
    let claimed = access::claim_pubkey(bucket.as_ref(), &lab.calm.cipher, &fingerprint, "alice").await;
    assert!(claimed.unwrap());
    let claim = lab.only_key_claim().await;
    let alices = Arc::clone(&lab.calm);
    let alice_adds = async move { assert_eq!(add_key(&alices, "alice").await.unwrap(), Cas::Ok) };
    // The first write only finds the claim there; the second is the takeover.
    let (busy, bucket) = lab.over(Interrupted::new(bucket, Before::Put, claim, alice_adds).skipping(1));

    let added = add_key(&busy, "bob").await;

    assert!(bucket.happened().await);
    lab.assert_key_is_only("alice", "bob").await;
    assert!(added.is_err(), "{added:?}");
}

#[tokio::test]
async fn an_account_created_with_a_key_taken_meanwhile_is_not_created() {
    let lab = Lab::new(&["bob"]).await;
    let bobs = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Put, ALICE, async move {
        assert_eq!(add_key(&bobs, "bob").await.unwrap(), Cas::Ok);
    });
    let alice = user::NewUser {
        username: "alice",
        email: None,
        pubkey: Some(KEY),
        password_plain: None,
        is_admin: false,
        repos_field: "",
        locale: Locale::En,
    };

    let created = user::create(&busy, alice).await.unwrap();

    assert!(bucket.happened().await);
    lab.assert_key_is_only("bob", "alice").await;
    assert_eq!(created, None);
    assert!(lab.user("alice").await.is_none());
}

/// alice's record has lost the key and bob takes it, and only then does her
/// removal get to the index.
#[tokio::test]
async fn removing_a_key_leaves_the_claim_of_whoever_added_it_since() {
    let lab = Lab::new(&["alice", "bob"]).await;
    add_key(&lab.calm, "alice").await.unwrap();
    let claim = lab.only_key_claim().await;
    let bobs = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Delete, claim, async move {
        assert_eq!(add_key(&bobs, "bob").await.unwrap(), Cas::Ok);
    });
    let fingerprint = access::key_fingerprint(KEY).unwrap();

    let removed = user::remove_pubkey(&busy, "alice", &fingerprint, Locale::En).await;

    assert_eq!(removed.unwrap(), Cas::Ok);
    assert!(bucket.happened().await);
    lab.assert_key_is_only("bob", "alice").await;
}

/// The add lost to another edit of the account, so the key is free again.
#[tokio::test]
async fn an_add_that_lost_to_another_edit_leaves_no_claim() {
    let lab = Lab::new(&["alice"]).await;
    let admins = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Put, ALICE, async move {
        let edited = user::toggle_admin(&admins, "alice", Locale::En).await;
        assert_eq!(edited.unwrap(), Cas::Ok);
    });

    assert_eq!(add_key(&busy, "alice").await.unwrap(), Cas::Conflict);

    assert!(bucket.happened().await);
    let claims = lab.key_claims().await;
    assert!(claims.is_empty(), "{claims:?}");
}

#[tokio::test]
async fn adding_a_key_again_keeps_one_copy() {
    let lab = Lab::new(&["alice"]).await;
    for _ in 0..2 {
        assert_eq!(add_key(&lab.calm, "alice").await.unwrap(), Cas::Ok);
    }
    assert_eq!(lab.user("alice").await.unwrap().pubkeys, [KEY]);
}

#[tokio::test]
async fn an_address_two_accounts_add_at_once_stays_with_one() {
    let lab = Lab::new(&["alice", "bob"]).await;
    let bobs = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Put, ALICE, async move {
        assert_eq!(add_email(&bobs, "bob").await.unwrap(), Cas::Ok);
    });

    let added = add_email(&busy, "alice").await;

    assert!(bucket.happened().await);
    let alice = lab.user("alice").await.unwrap();
    assert!(alice.secondary_emails.is_empty(), "{:?}", alice.secondary_emails);
    let found = access::resolve_by_secondary_email(lab.calm.backend.as_ref(), &lab.calm.cipher, EMAIL).await;
    assert_eq!(found.unwrap().map(|u| u.username).as_deref(), Some("bob"));
    assert!(added.is_err(), "{added:?}");
}
