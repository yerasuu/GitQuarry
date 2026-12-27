//! A local user's own credential toward a linked [`crate::entities::Peer`] —
//! federation layer 4's other half. Distinct from [`crate::entities::AccessToken`]
//! (a credential *this* instance mints for someone else to use against
//! *it*): this is the reverse — which secret *this* user pastes in to use
//! *against* a peer instance B, where B minted it and holds the only
//! record of what it's scoped to. Opaque here, just stored for outbound
//! calls against B to attach as a `Bearer` credential.
//!
//! `.conf/peer-tokens/<user_uid>/<peer_name>.json` — a per-user-scoped
//! [`Collection`], built with [`Collection::new_owned`] rather than
//! `#[derive(Entity)]`, since the derive's `#[entity(collection = "...")]`
//! needs a compile-time string literal, which can't embed a per-user uid
//! computed at runtime. Genuinely sensitive data, not a hint/cache — lives
//! under `.conf/peer-tokens/`, not `.conf/index/` — but no extra crypto of
//! its own is needed beyond what every object already gets: `s3db`
//! encrypts everything uploaded unconditionally.
//!
//! Also reused, unchanged, for the sister-instance handshake secret
//! exchange (`docs/federation-binary-split-concept.md` section 7) — same
//! "an opaque secret linking this instance to another one" shape, no need
//! for a second mechanism. It is filed under the instance's own, empty uid:
//! `.conf/peer-tokens//<peer_name>.json`, which a listing of
//! `.conf/peer-tokens/` on the `files` engine returns with a single slash.

use crate::entities::Peer;
use crate::user_error::UserError;
use anyhow::{Context, Result, bail};
use gitquarry_wire::Uid;
use gitquarry_wire::address::shown_url;
use gitquarry_wire::time::{format_unix_secs, unix_secs};
use gitquarry_wire::without_contents;
use s3db::{Backend, Cas, Cipher, Collection, list_all_keys};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const PEER_TOKENS_PREFIX: &str = ".conf/peer-tokens/";

const MAX_SECRET_LEN: usize = 512;
const MAX_PEER_LABEL_LEN: usize = 128;

/// One linked credential: the opaque secret B minted, plus a display-only
/// label — no `expires_at`/`repos`/`write` here, since B is the only party
/// that knows or enforces any of that; A just holds whatever secret it was
/// given.
#[derive(Default, Serialize, Deserialize)]
pub struct PeerCredential {
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub linked_at: String,
    /// The [`Peer::link_id`] and `web_base_url` of the link this secret was
    /// given for. Both empty on a credential stored before they existed.
    #[serde(default)]
    pub peer_link_id: String,
    #[serde(default)]
    pub peer_web_base_url: String,
}

/// Leaves the secret out: it is stored to be sent, so it is in clear here,
/// and a `{:?}` of anything holding one would log it. The URL goes without the
/// credentials an old link may have in it.
impl std::fmt::Debug for PeerCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerCredential")
            .field("secret", &"***")
            .field("label", &self.label)
            .field("linked_at", &self.linked_at)
            .field("peer_link_id", &self.peer_link_id)
            .field("peer_web_base_url", &shown_url(&self.peer_web_base_url))
            .finish()
    }
}

impl PeerCredential {
    /// Whether this secret may be sent to `peer`: only to the link it was
    /// stored for, at the address it had then. A credential from before the
    /// binding existed is only honoured for a peer equally old, since a
    /// peer linked by this code always has a `link_id` and the old record
    /// can't say which link it came from.
    fn issued_for(&self, peer: &Peer) -> bool {
        if self.peer_link_id.is_empty() && self.peer_web_base_url.is_empty() {
            return peer.link_id.is_empty();
        }
        self.peer_link_id == peer.link_id && same_base_url(&self.peer_web_base_url, &peer.web_base_url)
    }
}

/// Equal once parsed, so a trailing slash or the case of the scheme and
/// host doesn't make the same address look like another one. An address
/// that doesn't parse is compared as written.
fn same_base_url(a: &str, b: &str) -> bool {
    let canonical = |url: &str| {
        let url = url.trim();
        reqwest::Url::parse(url)
            .map_or_else(|_| url.to_string(), String::from)
            .trim_end_matches('/')
            .to_string()
    };
    canonical(a) == canonical(b)
}

/// Validates a credential's secret/label before storing — not a format
/// check: the secret is opaque, minted by another instance entirely, so
/// there's nothing about its shape to validate beyond "not empty, not
/// unbounded".
pub fn validate_peer_credential(secret: &str, label: &str) -> Result<()> {
    if secret.trim().is_empty() || secret.len() > MAX_SECRET_LEN {
        bail!("empty or too-long secret (max {MAX_SECRET_LEN})");
    }
    if label.len() > MAX_PEER_LABEL_LEN {
        bail!("too-long label (max {MAX_PEER_LABEL_LEN})");
    }
    if secret.contains(|c: char| c.is_control()) {
        bail!("invalid secret (control characters)");
    }
    Ok(())
}

fn peer_tokens_collection(user_uid: &Uid) -> Collection {
    Collection::new_owned(format!(".conf/peer-tokens/{user_uid}")).without_history()
}

/// Upsert, not create-only: unlike [`crate::entities::AccessToken`] (minted
/// once, secret never re-enterable), a peer credential is exactly the kind
/// of thing a user re-pastes after rotating it on B's side — always
/// overwrites whatever was there for this `(user_uid, peer.name)` pair, one
/// stored at the same time included, and binds it to `peer`'s current link
/// (see [`PeerCredential::peer_link_id`]).
///
/// # Errors
///
/// The credential couldn't be read or written, or kept changing: `secret` is
/// not the one stored.
pub async fn set_peer_credential(
    backend: &dyn Backend,
    cipher: &Cipher,
    user_uid: &Uid,
    peer: &Peer,
    secret: &str,
    label: &str,
) -> Result<()> {
    const MAX_ATTEMPTS: usize = 5;
    let collection = peer_tokens_collection(user_uid);
    let credential = PeerCredential {
        secret: secret.to_string(),
        label: label.to_string(),
        linked_at: format_unix_secs(unix_secs()),
        peer_link_id: peer.link_id.clone(),
        peer_web_base_url: peer.web_base_url.clone(),
    };
    for _ in 0..MAX_ATTEMPTS {
        let (_existing, etag) = collection.get::<PeerCredential>(backend, cipher, &peer.name).await?;
        let cas = collection
            .put(backend, cipher, &peer.name, &credential, etag.as_deref())
            .await?;
        if cas == Cas::Ok {
            // Of one unlinked before. Best-effort: unlinking this one retries it.
            if let Err(e) = super::history::forget_history_of(backend, &collection, &peer.name).await {
                tracing::warn!(target: "gitquarry_federation::peer_tokens", peer = %peer.name, error = %without_contents(&e), "archived copies of an unlinked credential not purged");
            }
            return Ok(());
        }
    }
    bail!(UserError::translated(
        gitquarry_i18n::web::federation_tokens::credential_kept_changing
    ));
}

/// The credential `user_uid` holds for `peer`, only if it was stored for
/// this very link: `None` for one left behind by an earlier peer of the same
/// name, or by this one before its address changed, which must never reach
/// whoever answers there now.
pub async fn get_peer_credential(
    backend: &dyn Backend,
    cipher: &Cipher,
    user_uid: &Uid,
    peer: &Peer,
) -> Result<Option<PeerCredential>> {
    Ok(stored_credential(backend, cipher, user_uid, &peer.name)
        .await?
        .filter(|credential| credential.issued_for(peer)))
}

async fn stored_credential(
    backend: &dyn Backend,
    cipher: &Cipher,
    user_uid: &Uid,
    peer_name: &str,
) -> Result<Option<PeerCredential>> {
    let collection = peer_tokens_collection(user_uid);
    let (stored, _) = collection.get::<PeerCredential>(backend, cipher, peer_name).await?;
    if stored.is_some() || *user_uid != Uid::default() {
        return Ok(stored);
    }
    if !restore_double_slash(backend, cipher, &collection, peer_name).await? {
        return Ok(None);
    }
    Ok(collection.get::<PeerCredential>(backend, cipher, peer_name).await?.0)
}

/// Where the `files` engine lists the instance's own credential for
/// `peer_name`, and so where a copy of such a bucket made key by key
/// (`s3db-local-migrate`) has it.
fn single_slash_key(peer_name: &str) -> String {
    format!("{PEER_TOKENS_PREFIX}{peer_name}.json")
}

/// Moves the instance credential of a bucket that left the `files` engine back
/// to the key it was sealed for: every sister's calls would be refused without
/// it, and no backup could open it. `false` if there is none to move. Only to
/// be called with nothing at that key: on `files` itself both are one object.
///
/// # Errors
///
/// A bucket error, or an object that wasn't sealed for that key, left alone.
async fn restore_double_slash(
    backend: &dyn Backend,
    cipher: &Cipher,
    collection: &Collection,
    peer_name: &str,
) -> Result<bool> {
    let listed = single_slash_key(peer_name);
    let (sealed, Some(etag)) = backend.get(&listed).await? else {
        return Ok(false);
    };
    let key = collection.key(peer_name)?;
    cipher
        .open(&key, &sealed)
        .with_context(|| format!("opening {listed} as the credential of {key}"))?;
    if backend.put_cas(&key, sealed, None).await? == Cas::Ok
        && let Err(e) = backend.delete_cas(&listed, &etag).await
    {
        tracing::warn!(target: "gitquarry_federation::peer_tokens", key = %listed, error = %without_contents(&e), "couldn't delete the old copy of a sister's secret; unlinking the peer does");
    }
    Ok(true)
}

/// Every peer this `user_uid` has a credential linked for, sorted by peer
/// name — small by construction.
pub async fn list_peer_credentials(
    backend: &dyn Backend,
    cipher: &Cipher,
    user_uid: &Uid,
) -> Result<Vec<(String, PeerCredential)>> {
    let names = peer_tokens_collection(user_uid).list_names(backend).await?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        if let Some(credential) = stored_credential(backend, cipher, user_uid, &name).await? {
            out.push((name, credential));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Unlinks the credential `user_uid` holds for `peer_name`, then forgets
/// the copies s3db archived of it: this one's and those any earlier
/// deletion of this user's credentials left behind. A no-op for a
/// credential that doesn't exist, apart from that sweep.
///
/// # Errors
///
/// A failed delete, with the credential still linked. A failed purge of
/// the archived copies, with the credential already unlinked: what is left
/// is a secret another instance honours, so the user has to learn the
/// unlink didn't finish (and may want to revoke it on that peer) instead of
/// reading "credential unlinked".
pub async fn delete_peer_credential(
    backend: &dyn Backend,
    cipher: &Cipher,
    user_uid: &Uid,
    peer_name: &str,
) -> Result<()> {
    let collection = peer_tokens_collection(user_uid);
    collection
        .delete(backend, cipher, peer_name)
        .await
        .context(UserError::translated(
            gitquarry_i18n::web::federation_tokens::credential_still_linked,
        ))?;
    let purged = async {
        // Apart from the rest: the user may have linked the peer again by now.
        super::history::forget_history_of(backend, &collection, peer_name).await?;
        super::history::forget_deleted_history(backend, &collection).await
    };
    purged.await.context(UserError::translated(
        gitquarry_i18n::web::federation_tokens::credential_copy_left,
    ))?;
    if *user_uid == Uid::default() {
        delete_single_slash_secret(backend, peer_name)
            .await
            .context(UserError::translated(
                gitquarry_i18n::web::federation_tokens::credential_copy_left,
            ))?;
    }
    Ok(())
}

/// The instance credential under [`single_slash_key`], in a bucket that tells
/// that key from the collection's own `//`. Straight on the bucket: it was
/// sealed for the `//` key, so [`Collection::delete`] couldn't open it under
/// this one.
async fn delete_single_slash_secret(backend: &dyn Backend, peer_name: &str) -> Result<()> {
    let deleted = backend.delete(&single_slash_key(peer_name)).await?;
    if deleted.confirmed < deleted.attempted {
        bail!("the bucket didn't confirm the delete");
    }
    Ok(())
}

/// Deletes the credential every user, and the sister handshake under the
/// instance's own pseudo-user, holds for `peer_name`, archived copies
/// included: what unlinking that peer leaves nothing of. Adds each to `purged`
/// as it goes, for a caller that has to say what a failure left done.
///
/// # Errors
///
/// A bucket error listing the credentials, or the first one that couldn't
/// be deleted (see [`delete_peer_credential`]); those not reached yet stay
/// for a retry.
pub async fn purge_peer_credentials(
    backend: &dyn Backend,
    cipher: &Cipher,
    peer_name: &str,
    purged: &mut usize,
) -> Result<()> {
    let entry = format!("{peer_name}.json");
    let holders: BTreeSet<String> = list_all_keys(backend, PEER_TOKENS_PREFIX)
        .await
        .context("listing the credentials held for the peer")?
        .iter()
        .filter_map(|key| {
            let rest = key.strip_prefix(PEER_TOKENS_PREFIX)?;
            // No slash left is the instance's own, as the `files` engine lists it.
            let (uid, name) = rest.split_once('/').unwrap_or(("", rest));
            // There, its `.deleted/` also looks like a user's.
            (name == entry && !uid.starts_with('.')).then(|| uid.to_string())
        })
        .collect();
    for uid in holders {
        delete_peer_credential(backend, cipher, &Uid::from(uid), peer_name).await?;
        *purged += 1;
    }
    Ok(())
}
