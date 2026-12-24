//! Every mutation of a [`crate::access::PeerCredential`] goes through here —
//! federation layer 4. Same `domain`/`web` boundary [`crate::domain::peer`]'s
//! doc comment describes.

use crate::access;
use crate::access::PeerCredential;
use crate::entities::Peer;
use crate::user_error::UserError;
use anyhow::Result;
use gitquarry_wire::Uid;
use s3db::{Backend, Cipher};

/// `Err` if `peer_name` isn't a peer this instance actually has linked —
/// pasting a credential for a made-up or no-longer-linked peer name would
/// just be dead data nothing ever reads.
pub async fn set(
    backend: &dyn Backend,
    cipher: &Cipher,
    user_uid: &Uid,
    peer_name: &str,
    secret: &str,
    label: &str,
) -> Result<()> {
    access::validate_peer_credential(secret, label).map_err(UserError::from_check)?;
    let Some(peer) = access::get_peer(backend, cipher, peer_name).await? else {
        let name = peer_name.to_string();
        return Err(UserError::translated(move |locale| {
            gitquarry_i18n::web::federation_tokens::no_such_peer(locale, &name)
        })
        .into());
    };
    access::set_peer_credential(backend, cipher, user_uid, &peer, secret, label).await
}

pub async fn list(backend: &dyn Backend, cipher: &Cipher, user_uid: &Uid) -> Result<Vec<(String, PeerCredential)>> {
    access::list_peer_credentials(backend, cipher, user_uid).await
}

/// The one credential a PR-proxy call against `peer` needs to act as
/// `user_uid`. `None` if this user never linked one for this very link (see
/// [`access::get_peer_credential`]).
pub async fn get(
    backend: &dyn Backend,
    cipher: &Cipher,
    user_uid: &Uid,
    peer: &Peer,
) -> Result<Option<PeerCredential>> {
    access::get_peer_credential(backend, cipher, user_uid, peer).await
}

/// # Errors
///
/// See [`access::delete_peer_credential`].
pub async fn delete(backend: &dyn Backend, cipher: &Cipher, user_uid: &Uid, peer_name: &str) -> Result<()> {
    access::delete_peer_credential(backend, cipher, user_uid, peer_name).await
}
