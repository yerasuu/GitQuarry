//! Who follows an issue without being its author or one of its assignees, in one
//! object apart from the issue: `issues/<n>/subscribers`. Apart because a release
//! that doesn't know a field drops it when it writes the issue, and so that a
//! comment never races an edit. Nothing here tells whether they may still read the
//! issue: core decides that whenever there is something to tell them.

use crate::storage::REPOS_PREFIX;
use crate::storage::issue_questions::Person;
use anyhow::Result;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::MAX_ISSUE_SUBSCRIBERS;
use s3db::{Backend, Collection, Update};
use s3db_crypto::Cipher;
use serde::{Deserialize, Serialize};

const NAME: &str = "subscribers";

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Subscribers {
    /// In the order they came, each uid once.
    #[serde(default)]
    accounts: Vec<Person>,
}

fn collection(uid: &Uid, number: u64) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issues/{number}")).without_history()
}

/// Everybody subscribed to issue `number`.
///
/// # Errors
///
/// The object can't be read.
pub async fn list(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, number: u64) -> Result<Vec<Person>> {
    let (found, _etag) = collection(uid, number)
        .get::<Subscribers>(backend, cipher, NAME)
        .await?;
    Ok(found.map(|found| found.accounts).unwrap_or_default())
}

/// Subscribes `people` to issue `number`, those who aren't yet and have a uid.
/// Past [`MAX_ISSUE_SUBSCRIBERS`] the rest are left out.
///
/// # Errors
///
/// The object can't be read or written.
pub async fn add(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, number: u64, people: &[Person]) -> Result<()> {
    if people.is_empty() {
        return Ok(());
    }
    collection(uid, number)
        .update(backend, cipher, NAME, |held: &mut Subscribers| {
            let before = held.accounts.len();
            for person in people {
                if held.accounts.len() < MAX_ISSUE_SUBSCRIBERS
                    && !person.uid.is_empty()
                    && held.accounts.iter().all(|other| other.uid != person.uid)
                {
                    held.accounts.push(person.clone());
                }
            }
            Ok(if held.accounts.len() > before {
                Update::Write
            } else {
                Update::Keep
            })
        })
        .await?;
    Ok(())
}
