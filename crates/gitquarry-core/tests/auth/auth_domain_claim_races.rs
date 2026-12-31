//! Two accounts taking the same key or address at once: only one of them may
//! end up holding it, and the index has to lead to that one.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::{pat::RoleTokens, user};
use gitquarry_core::auth::entities::{User, UserIndexes};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::crossed::Crossed;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::refusing_deletes;
use gitquarry_test_support::{account, avatar, ctx};
use s3db::Entity;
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

    let created = user::create(&busy, newcomer(None, Some(KEY)), &mut Vec::new())
        .await
        .unwrap();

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
    let _ = add_key(&lab.calm, "alice").await.unwrap();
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
        let edited = user::set_admin(&admins, "alice", true, &mut RoleTokens::default(), Locale::En).await;
        edited.unwrap();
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

/// The bucket key of the claim on [`EMAIL`] as a primary address: URL-safe
/// base64 of it.
const EMAIL_CLAIM: &str = ".conf/users.index/email/c2hhcmVkQGV4YW1wbGUuY29t.json";

async fn set_email(ctx: &AppContext, name: &str, email: &str) -> anyhow::Result<Cas> {
    user::set_email(ctx, name, Some(email), Locale::En).await
}

fn newcomer<'a>(email: Option<&str>, pubkey: Option<&'a str>) -> user::NewUser<'a> {
    user::NewUser {
        username: "alice",
        email: email.map(str::to_string),
        pubkey,
        password_plain: None,
        is_admin: false,
        repos_field: "",
        locale: Locale::En,
    }
}

impl Lab {
    /// Who signs in by `email`.
    async fn holder(&self, email: &str) -> Option<String> {
        access::resolve_by_email(self.calm.backend.as_ref(), &self.calm.cipher, email)
            .await
            .unwrap()
            .map(|u| u.username)
    }

    /// What a crash between the claim and the record leaves: [`EMAIL`]
    /// claimed for `name`, who doesn't have it.
    async fn claim_email_only(&self, name: &str) {
        let mut unfinished = self.user(name).await.unwrap();
        unfinished.email = Some(EMAIL.to_string());
        let claimed = unfinished
            .claim_email(self.calm.backend.as_ref(), &self.calm.cipher)
            .await;
        assert!(claimed.unwrap());
        assert!(self.calm.backend.get(EMAIL_CLAIM).await.unwrap().1.is_some());
    }
}

/// bob's edit runs whole between alice's claim and the write of her record.
#[tokio::test]
async fn an_email_two_accounts_set_at_once_stays_with_one() {
    let lab = Lab::new(&["alice", "bob"]).await;
    let _ = set_email(&lab.calm, "alice", "old@example.com").await.unwrap();
    let bobs = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Put, ALICE, async move {
        assert_eq!(set_email(&bobs, "bob", EMAIL).await.unwrap(), Cas::Ok);
    });

    let set = set_email(&busy, "alice", EMAIL).await;

    assert!(bucket.happened().await);
    assert!(set.is_err(), "{set:?}");
    assert_eq!(lab.holder(EMAIL).await.as_deref(), Some("bob"));
    assert_eq!(lab.holder("old@example.com").await.as_deref(), Some("alice"));
}

#[tokio::test]
async fn an_email_claimed_by_an_edit_that_never_finished_can_be_set() {
    let lab = Lab::new(&["alice", "bob"]).await;
    lab.claim_email_only("alice").await;

    assert_eq!(set_email(&lab.calm, "bob", EMAIL).await.unwrap(), Cas::Ok);

    assert_eq!(lab.holder(EMAIL).await.as_deref(), Some("bob"));
}

/// alice's record has the new address and bob takes the old one, and only
/// then does her edit get to the index.
#[tokio::test]
async fn changing_an_email_leaves_the_claim_of_whoever_set_it_since() {
    let lab = Lab::new(&["alice", "bob"]).await;
    let _ = set_email(&lab.calm, "alice", EMAIL).await.unwrap();
    let bobs = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Delete, EMAIL_CLAIM, async move {
        assert_eq!(set_email(&bobs, "bob", EMAIL).await.unwrap(), Cas::Ok);
    });

    let set = set_email(&busy, "alice", "new@example.com").await;

    assert_eq!(set.unwrap(), Cas::Ok);
    assert!(bucket.happened().await);
    assert_eq!(lab.holder(EMAIL).await.as_deref(), Some("bob"));
}

#[tokio::test]
async fn an_account_is_created_over_claims_nobody_stands_on() {
    let lab = Lab::new(&["bob"]).await;
    lab.claim_email_only("bob").await;
    let fingerprint = access::key_fingerprint(KEY).unwrap();
    let claimed = access::claim_pubkey(lab.calm.backend.as_ref(), &lab.calm.cipher, &fingerprint, "bob").await;
    assert!(claimed.unwrap());

    let created = user::create(&lab.calm, newcomer(Some(EMAIL), Some(KEY)), &mut Vec::new()).await;

    assert_eq!(created.unwrap(), Some(Cas::Ok));
    lab.assert_key_is_only("alice", "bob").await;
    assert_eq!(lab.holder(EMAIL).await.as_deref(), Some("alice"));
}

#[tokio::test]
async fn an_account_created_with_an_email_taken_meanwhile_is_not_created() {
    let lab = Lab::new(&["bob"]).await;
    let bobs = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Put, ALICE, async move {
        assert_eq!(set_email(&bobs, "bob", EMAIL).await.unwrap(), Cas::Ok);
    });

    let created = user::create(&busy, newcomer(Some(EMAIL), None), &mut Vec::new()).await;

    assert!(bucket.happened().await);
    assert_eq!(created.unwrap(), None);
    assert!(lab.user("alice").await.is_none());
    assert_eq!(lab.holder(EMAIL).await.as_deref(), Some("bob"));
}

/// How many claims on secondary addresses the bucket has.
async fn secondary_claims(lab: &Lab) -> usize {
    let claims = lab.calm.backend.list_prefix(".conf/index/secondary-email/").await;
    claims.unwrap().len()
}

#[tokio::test]
async fn an_address_added_while_another_account_sets_it_as_its_email_is_refused() {
    let lab = Lab::new(&["alice", "bob"]).await;
    let bobs = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Put, ALICE, async move {
        assert_eq!(set_email(&bobs, "bob", EMAIL).await.unwrap(), Cas::Ok);
    });

    let added = add_email(&busy, "alice").await;

    assert!(bucket.happened().await);
    assert!(added.is_err(), "{added:?}");
    assert!(lab.user("alice").await.unwrap().secondary_emails.is_empty());
    assert_eq!(secondary_claims(&lab).await, 0);
    assert_eq!(lab.holder(EMAIL).await.as_deref(), Some("bob"));
}

#[tokio::test]
async fn an_email_set_while_another_account_adds_the_address_is_refused() {
    let lab = Lab::new(&["alice", "bob"]).await;
    let _ = set_email(&lab.calm, "alice", "old@example.com").await.unwrap();
    let bobs = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Put, ALICE, async move {
        assert_eq!(add_email(&bobs, "bob").await.unwrap(), Cas::Ok);
    });

    let set = set_email(&busy, "alice", EMAIL).await;

    assert!(bucket.happened().await);
    assert!(set.is_err(), "{set:?}");
    assert_eq!(lab.holder("old@example.com").await.as_deref(), Some("alice"));
    assert!(lab.calm.backend.get(EMAIL_CLAIM).await.unwrap().1.is_none());
    let found = access::resolve_by_any_email(lab.calm.backend.as_ref(), &lab.calm.cipher, EMAIL).await;
    assert_eq!(found.unwrap().map(|u| u.username).as_deref(), Some("bob"));
}

#[tokio::test]
async fn an_account_created_with_an_email_added_elsewhere_meanwhile_is_not_created() {
    let lab = Lab::new(&["bob"]).await;
    let bobs = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Put, ALICE, async move {
        assert_eq!(add_email(&bobs, "bob").await.unwrap(), Cas::Ok);
    });

    let created = user::create(&busy, newcomer(Some(EMAIL), None), &mut Vec::new()).await;

    assert!(bucket.happened().await);
    assert_eq!(created.unwrap(), None);
    assert!(lab.user("alice").await.is_none());
    assert!(lab.calm.backend.get(EMAIL_CLAIM).await.unwrap().1.is_none());
}

/// A repo with no namespace, whose name is the username [`newcomer`] asks for.
async fn repo_called_alice(ctx: &AppContext) {
    let created = repo::create(ctx, "alice", None, None, None, Visibility::Private).await;
    assert!(created.unwrap().is_some());
}

/// Neither the account nor its reservation, which would keep a group off the
/// name too.
async fn assert_no_account_alice(lab: &Lab) {
    assert!(lab.user("alice").await.is_none());
    let reserved = access::namespace_reserved(lab.calm.backend.as_ref(), &lab.calm.cipher, "alice").await;
    assert!(!reserved.unwrap());
}

#[tokio::test]
async fn an_account_is_not_created_under_the_name_of_a_repo() {
    let lab = Lab::new(&[]).await;
    repo_called_alice(&lab.calm).await;

    let created = user::create(&lab.calm, newcomer(None, None), &mut Vec::new()).await;

    assert_eq!(created.unwrap(), None);
    assert_no_account_alice(&lab).await;
}

#[tokio::test]
async fn an_account_whose_name_a_repo_takes_meanwhile_is_not_created() {
    let lab = Lab::new(&[]).await;
    let other = Arc::clone(&lab.calm);
    let reservation = access::namespace_reservation_key("alice").unwrap();
    let (busy, bucket) = lab.interrupted(Before::Put, reservation, async move {
        repo_called_alice(&other).await;
    });

    let created = user::create(&busy, newcomer(None, None), &mut Vec::new()).await;

    assert!(bucket.happened().await);
    assert_eq!(created.unwrap(), None);
    assert_no_account_alice(&lab).await;
}

/// Each finds the other one when it checks again: the repo gives up, so the
/// account mustn't.
#[tokio::test]
async fn an_account_and_a_repo_that_take_one_name_at_once_are_not_both_refused() {
    /// The claim on `alice` as a repo's name.
    const REPO_CLAIM: &str = ".conf/index/repo-name/YWxpY2U.json";
    let lab = Lab::new(&[]).await;
    let reservation = access::namespace_reservation_key("alice").unwrap();
    let crossed = Arc::new(Crossed::new(Arc::clone(&lab.calm.backend), REPO_CLAIM, reservation));
    let host = |name: &str| AppContext {
        backend: Arc::clone(&crossed) as _,
        ..ctx(&lab.dir.path().join(name))
    };
    let (one, another) = (host("one"), host("another"));

    let mut revoked = Vec::new();
    let (account, repo) = tokio::join!(
        user::create(&one, newcomer(None, None), &mut revoked),
        repo::create(&another, "alice", None, None, None, Visibility::Private)
    );

    assert!(crossed.happened());
    assert_eq!(account.unwrap(), Some(Cas::Ok));
    assert!(repo.unwrap().is_none());
    assert!(lab.user("alice").await.is_some());
    assert!(lab.calm.resolve_repo("alice").await.unwrap().is_none());
}

/// The name is taken and the new account gone, whatever the bucket keeps of
/// one deleted before.
#[tokio::test]
async fn an_account_taken_back_is_not_said_to_stay_for_what_older_ones_left() {
    for kept in [".conf/users/.history/", "avatars/"] {
        let lab = Lab::new(&["old"]).await;
        User::delete(lab.calm.backend.as_ref(), &lab.calm.cipher, "old")
            .await
            .unwrap();
        // Of an earlier alice, deleted by a version that left it.
        account(&lab.calm, "alice", None).await;
        avatar(&lab.calm, "alice").await;
        let (_, etag) = access::get_user(lab.calm.backend.as_ref(), &lab.calm.cipher, "alice")
            .await
            .unwrap();
        let gone = access::delete_user_object(lab.calm.backend.as_ref(), "alice", &etag.unwrap()).await;
        assert_eq!(gone.unwrap(), Cas::Ok);
        access::release_namespace(lab.calm.backend.as_ref(), "alice").await;
        let other = Arc::clone(&lab.calm);
        let reservation = access::namespace_reservation_key("alice").unwrap();
        let (busy, bucket) = lab.interrupted(Before::Put, reservation, async move {
            repo_called_alice(&other).await;
        });

        let created = user::create(&refusing_deletes(busy, kept), newcomer(None, None), &mut Vec::new()).await;

        assert!(bucket.happened().await);
        assert_eq!(created.unwrap(), None, "{kept}");
        assert_no_account_alice(&lab).await;
    }
}
