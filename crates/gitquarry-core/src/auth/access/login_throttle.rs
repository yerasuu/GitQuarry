//! Running count of users with a password set — a single tiny counter
//! object instead of fetching every user just to answer one boolean.

use crate::crypto::Cipher;
use crate::storage::Backend;
use anyhow::Result;
use futures::stream::{self, StreamExt};
use s3db::{Singleton, Update};
use serde::{Deserialize, Serialize};

const PASSWORD_LOGIN_COUNT: Singleton = Singleton::new(".conf/index/password-login-count.json");

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PasswordLoginCount {
    #[serde(default)]
    count: u32,
}

/// How many user records [`any_password_login`] reads at once.
const USER_READS: usize = 16;

/// The running count of users with a password set, `None` if the counter was
/// never written. A hint: it can have drifted from the user records either
/// way, so "nobody has a password" is a question for [`any_password_login`].
pub async fn password_login_count(backend: &dyn Backend, cipher: &Cipher) -> Result<Option<u32>> {
    let (count, etag) = PASSWORD_LOGIN_COUNT.get::<PasswordLoginCount>(backend, cipher).await?;
    Ok(etag.is_some().then_some(count.count))
}

/// Whether any user can log in with a password. A positive counter answers
/// it with one small read; zero or absent is checked against the user records
/// first, because a drifted counter would otherwise pass a configured
/// instance off as a fresh one and lock its admins out.
///
/// # Errors
///
/// The counter, the listing or a user record couldn't be read and no other
/// record settled it. That is "can't tell", never "nobody".
pub async fn any_password_login(backend: &dyn Backend, cipher: &Cipher) -> Result<bool> {
    if password_login_count(backend, cipher)
        .await?
        .is_some_and(|count| count > 0)
    {
        return Ok(true);
    }
    // Not `list_all_users`, which leaves out the records it couldn't read.
    let mut users = stream::iter(super::list_usernames(backend).await?)
        .map(|username| async move { super::get_user(backend, cipher, &username).await })
        .buffer_unordered(USER_READS);
    let mut unreadable = None;
    while let Some(read) = users.next().await {
        match read {
            Ok((Some(user), _)) if user.password_hash.is_some() => return Ok(true),
            Ok(_) => {}
            Err(e) => unreadable = Some(e),
        }
    }
    unreadable.map_or(Ok(false), Err)
}

/// Adds `delta` to the password-login counter, retrying lost races. Call it
/// only for a change this caller itself landed, or one change counts twice.
///
/// A failure is logged, not returned: the user record it follows is already
/// stored, and [`any_password_login`] doesn't trust a zero.
pub async fn bump_password_login_count(backend: &dyn Backend, cipher: &Cipher, delta: i32) {
    let bumped = PASSWORD_LOGIN_COUNT
        .update(backend, cipher, |count: &mut PasswordLoginCount| {
            count.count = count.count.saturating_add_signed(delta);
            Ok(Update::Write)
        })
        .await;
    if let Err(error) = bumped {
        tracing::warn!(
            delta,
            error = format!("{error:#}"),
            "couldn't update the password-login counter"
        );
    }
}
