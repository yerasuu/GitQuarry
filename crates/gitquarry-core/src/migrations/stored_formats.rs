//! Migration 4: brings what s3db up to 0.6 stored (gitquarry 0.7.0 and
//! earlier) to what this release writes, through `s3db::compat`.
//!
//! Nothing needs it to work: every read takes both forms. What it gives is
//! protection. The streams those releases wrote (packs, LFS objects, release
//! files, package blobs) don't bind their chunks to one stream, so whoever can
//! write to the bucket could put together chunks of two versions of an object;
//! and the deletes of one name share a tombstone.
//!
//! Contract: the previous release can't read a resealed stream. The bucket's
//! key is proven by the caller, who has opened the cipher from the wrapped data
//! key, and each object is opened before it is sealed again.

use super::{Mode, Outcome, STREAM_READER_FLOOR};
use crate::crypto::Cipher;
use crate::storage::Backend;
use anyhow::{Context, Result};
use s3db::compat::{ApplyOptions, CheckOptions, Step, StepOutcome, apply, check};
use std::sync::Arc;
use tracing::warn;

/// Not `Step::SettleDeletes`, which has to be told every collection there is,
/// while gitquarry builds one per repo, issue and mirror: a delete that wasn't
/// confirmed fails the call that asked for it.
const STEPS: [Step; 4] = [
    Step::RecoverTransactions,
    Step::RecoverUpdates,
    Step::MoveTombstones,
    Step::ResealOlderFormats,
];

/// Whether a release that writes the current formats created the bucket, so
/// that it holds no other. Only since s3db 0.7 does the encryption config
/// carry a `bucket_id`, and one that lacks it never gains it.
///
/// # Errors
///
/// The encryption config couldn't be read.
pub(super) async fn born_current(backend: &dyn Backend) -> Result<bool> {
    let (config, _) = backend.get(s3db::bootstrap::ENCRYPTION_META_KEY).await?;
    let config: Option<serde_json::Value> = serde_json::from_slice(&config).ok();
    Ok(config.is_some_and(|config| config["bucket_id"].is_string()))
}

pub async fn run(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, mode: Mode) -> Result<Outcome> {
    match mode {
        Mode::Report => report(backend.as_ref(), cipher).await,
        Mode::Apply => rewrite(backend.as_ref(), cipher).await,
    }
}

async fn report(backend: &dyn Backend, cipher: &Cipher) -> Result<Outcome> {
    let found = check(backend, Some(cipher), &CheckOptions::default())
        .await
        .context("looking for what older releases stored")?;
    let mut outcome = Outcome::clean();
    let mut parts = Vec::new();
    for finding in &found.findings {
        let Some(step) = finding.fixed_by.filter(|step| STEPS.contains(step)) else {
            continue;
        };
        outcome.changed += usize::try_from(finding.count).unwrap_or(usize::MAX);
        parts.push(format!("{}: {}", step.name(), finding.count));
    }
    for blocker in found.blockers() {
        warn!(issue = ?blocker.issue, count = blocker.count, examples = ?blocker.examples, advice = blocker.advice,
            "this has to be settled before anything is rewritten");
    }
    outcome.summary = parts.join(", ");
    Ok(outcome)
}

/// As stored; `0` if there is nothing at `key`.
async fn stored_size(backend: &dyn Backend, key: &str) -> Result<u64> {
    let page = backend.list_page(key, None, 1).await?;
    let found = page.entries.first().filter(|(found, _)| found == key);
    Ok(found.map_or(0, |(_, size)| *size))
}

async fn rewrite(backend: &dyn Backend, cipher: &Cipher) -> Result<Outcome> {
    super::raise_reader_floor(backend, cipher, STREAM_READER_FLOOR).await?;
    let options = ApplyOptions::default().with_steps(STEPS);
    let done = apply(backend, cipher, &options)
        .await
        .context("rewriting what older releases stored")?;
    let mut outcome = Outcome::clean();
    let mut parts = Vec::new();
    for (step, ended) in &done.steps {
        match ended {
            StepOutcome::Done { changed } => {
                outcome.changed += usize::try_from(*changed).unwrap_or(usize::MAX);
                if *changed > 0 {
                    parts.push(format!("{}: {changed}", step.name()));
                }
            }
            unfinished => {
                warn!(step = step.name(), outcome = ?unfinished, "a rewrite step didn't run to its end");
                outcome.incomplete += 1;
            }
        }
    }
    let mut kept = 0;
    for left in &done.unmigrated {
        warn!(
            step = left.step.name(),
            key = left.key,
            reason = left.reason,
            "left as an older release stored it"
        );
        // One that s3db holds too large to rewrite stays so however often this runs.
        if left.step == Step::ResealOlderFormats && stored_size(backend, &left.key).await? > options.max_object_bytes {
            kept += 1;
        } else {
            outcome.incomplete += 1;
        }
    }
    if kept > 0 {
        parts.push(format!(
            "{kept} large object(s) kept in their older format, which stays readable"
        ));
    }
    outcome.summary = parts.join(", ");
    Ok(outcome)
}
