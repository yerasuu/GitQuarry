//! Who follows an issue without being its author or one of its assignees, in one
//! object apart from the issue: `issues/<n>/subscribers`. Apart because a release
//! that doesn't know a field drops it when it writes the issue, and so that a
//! comment never races an edit. Nothing here tells whether they may still read the
//! issue: core decides that whenever there is something to tell them.

use crate::storage::REPOS_PREFIX;
use crate::storage::issue_questions::Person;
use anyhow::Result;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{MAX_ISSUE_MUTES, MAX_ISSUE_SUBSCRIBERS, Subscription};
use s3db::{Backend, Collection, Update};
use s3db_crypto::Cipher;
use serde::{Deserialize, Serialize};

const NAME: &str = "subscribers";

/// No account is in both lists.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Subscribers {
    /// In the order they came, each uid once.
    #[serde(default)]
    pub accounts: Vec<Person>,
    /// Who isn't told of its comments, its author and its assignees included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub muted: Vec<Uid>,
}

/// There is no place left for what an account chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full;

impl Subscribers {
    /// What the account `uid` chose, or got by taking part.
    pub fn of(&self, uid: &Uid) -> Subscription {
        if self.muted.contains(uid) {
            Subscription::Muted
        } else if self.accounts.iter().any(|held| held.uid == *uid) {
            Subscription::Subscribed
        } else {
            Subscription::Default
        }
    }

    /// Puts `person` where `wanted` says, and whether that changed anything.
    ///
    /// # Errors
    ///
    /// [`Full`] past [`MAX_ISSUE_SUBSCRIBERS`] or [`MAX_ISSUE_MUTES`]; nothing changed.
    pub fn set(&mut self, person: &Person, wanted: Subscription) -> Result<bool, Full> {
        if self.of(&person.uid) == wanted {
            return Ok(false);
        }
        let is_full = match wanted {
            Subscription::Default => false,
            Subscription::Subscribed => self.accounts.len() >= MAX_ISSUE_SUBSCRIBERS,
            Subscription::Muted => self.muted.len() >= MAX_ISSUE_MUTES,
        };
        if is_full {
            return Err(Full);
        }
        self.accounts.retain(|held| held.uid != person.uid);
        self.muted.retain(|uid| *uid != person.uid);
        match wanted {
            Subscription::Default => {}
            Subscription::Subscribed => self.accounts.push(person.clone()),
            Subscription::Muted => self.muted.push(person.uid.clone()),
        }
        Ok(true)
    }
}

fn collection(uid: &Uid, number: u64) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issues/{number}")).without_history()
}

/// Who chose what on issue `number`; empty if nobody did.
///
/// # Errors
///
/// The object can't be read.
pub async fn get(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, number: u64) -> Result<Subscribers> {
    let (found, _etag) = collection(uid, number)
        .get::<Subscribers>(backend, cipher, NAME)
        .await?;
    Ok(found.unwrap_or_default())
}

/// Subscribes `people` to issue `number` for taking part in it: those who chose
/// nothing yet and have a uid. Past [`MAX_ISSUE_SUBSCRIBERS`] the rest are left out.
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
            let mut changed = Update::Keep;
            for person in people.iter().filter(|person| !person.uid.is_empty()) {
                if held.of(&person.uid) == Subscription::Default
                    && held.set(person, Subscription::Subscribed) == Ok(true)
                {
                    changed = Update::Write;
                }
            }
            Ok(changed)
        })
        .await?;
    Ok(())
}

/// Stores what `person`, who has a uid, chose on issue `number`.
///
/// # Errors
///
/// The object can't be read or written. The inner [`Full`] is for the caller to tell.
pub async fn choose(
    backend: &dyn Backend,
    cipher: &Cipher,
    (uid, number): (&Uid, u64),
    person: &Person,
    wanted: Subscription,
) -> Result<Result<(), Full>> {
    let mut outcome = Ok(());
    collection(uid, number)
        .update(backend, cipher, NAME, |held: &mut Subscribers| {
            let changed = held.set(person, wanted);
            outcome = changed.map(|_| ());
            Ok(if changed == Ok(true) {
                Update::Write
            } else {
                Update::Keep
            })
        })
        .await?;
    Ok(outcome)
}
