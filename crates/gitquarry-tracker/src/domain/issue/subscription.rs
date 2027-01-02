//! What one account chooses to be told of an issue. The issue is found for its
//! viewer first, so one they may not see answers as one that was never filed, and
//! no answer tells of anybody else who follows it.

use super::questions::find_issue;
use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_questions::Person;
use crate::storage::issue_subscribers::{self, Full};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{Subscription, Viewer};

/// What the account `uid` chose on issue `number`, or got by taking part in it.
///
/// # Errors
///
/// [`DomainError::NotFound`] for an issue that is missing or that `viewer` may not
/// see.
pub async fn get(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    uid: &Uid,
    locale: Locale,
) -> Result<Subscription> {
    find_issue(state, target, viewer, number, locale).await?;
    let held = issue_subscribers::get(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    Ok(held.of(uid))
}

/// Stores what `person` chose on issue `number`, open or closed, locked or not.
/// A `dry_run` checks all of it and stores nothing. It gives no access: who is told
/// of anything is decided each time by who may read the issue then.
///
/// # Errors
///
/// [`DomainError::NotFound`] as for [`get`], [`DomainError::LimitReached`] if as many
/// accounts as an issue takes chose the same.
pub async fn set(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    (person, wanted): (&Person, Subscription),
    dry_run: bool,
    locale: Locale,
) -> Result<()> {
    find_issue(state, target, viewer, number, locale).await?;
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let outcome = if dry_run {
        let mut held = issue_subscribers::get(backend, cipher, &target.uid, number).await?;
        held.set(person, wanted).map(|_| ())
    } else {
        issue_subscribers::choose(backend, cipher, (&target.uid, number), person, wanted).await?
    };
    if outcome == Err(Full) {
        bail!(DomainError::LimitReached(i18n::subscription_full(locale)));
    }
    Ok(())
}
