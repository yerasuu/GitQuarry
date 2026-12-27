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
//!
//! `s3db::compat` holds each object in memory, so it leaves the large ones, which
//! are rewritten here through files.

use super::{Mode, Outcome, STREAM_READER_FLOOR};
use crate::crypto::Cipher;
use crate::storage::Backend;
use anyhow::{Context, Result};
use gitquarry_wire::without_contents;
use s3db::compat::{ApplyOptions, CheckOptions, Step, StepOutcome, Unmigrated, apply, check};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempPath;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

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

/// What a bucket at this revision may still hold in an older format, `None` for
/// nothing: `gitquarry restore` puts back objects as an earlier release sealed
/// them, and a stamped migration doesn't run again for those.
///
/// # Errors
///
/// The bucket couldn't be read.
pub(super) async fn left_behind(backend: &dyn Backend, cipher: &Cipher) -> Result<Option<Outcome>> {
    let found = report(backend, cipher).await?;
    Ok((found.changed > 0).then_some(found))
}

async fn report(backend: &dyn Backend, cipher: &Cipher) -> Result<Outcome> {
    let found = check(backend, Some(cipher), &CheckOptions::default())
        .await
        .context("looking for what older releases stored")?;
    let mut outcome = Outcome::clean();
    // One entry per step: s3db has a finding for each collection and kind of object.
    let mut counts = [0; STEPS.len()];
    for finding in &found.findings {
        let Some(at) = finding
            .fixed_by
            .and_then(|step| STEPS.iter().position(|ours| *ours == step))
        else {
            continue;
        };
        counts[at] += finding.count;
        outcome.changed += usize::try_from(finding.count).unwrap_or(usize::MAX);
    }
    for blocker in found.blockers() {
        warn!(issue = ?blocker.issue, count = blocker.count, examples = ?blocker.examples, advice = blocker.advice,
            "this has to be settled before anything is rewritten");
    }
    outcome.summary = STEPS
        .iter()
        .zip(counts)
        .filter(|(_, count)| *count > 0)
        .map(|(step, count)| format!("{}: {count}", step.name()))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(outcome)
}

/// Why `left` wasn't rewritten, for an operator: some of s3db's reasons are
/// about calls and options of its own.
fn why_left(left: &Unmigrated) -> &str {
    if Path::new(&left.key).is_absolute() {
        "a file of the local spool, where a running process may hold writes that haven't reached the bucket: stop \
         the server and its modules, wait a minute and run this again"
    } else if left.reason.contains("::") || left.reason.contains(" step ") {
        "changed or deleted meanwhile"
    } else {
        &left.reason
    }
}

/// As stored; `0` if there is nothing at `key`.
async fn stored_size(backend: &dyn Backend, key: &str) -> Result<u64> {
    let page = backend.list_page(key, None, 1).await?;
    let found = page.entries.first().filter(|(found, _)| found == key);
    Ok(found.map_or(0, |(_, size)| *size))
}

fn scratch_file() -> Result<TempPath> {
    let file = tempfile::Builder::new().prefix(".gitquarry-reseal-").tempfile();
    Ok(file.context("creating a scratch file")?.into_temp_path())
}

/// Seals the stream at `key` again, one chunk in memory at a time. It takes twice
/// its size in the system's temp dir meanwhile.
///
/// The write isn't conditional, which no backend offers for a stream: everything
/// this large has its content in its name or a name of its own, so whatever is at
/// `key` by then has the same content. The new copy is read back whole first,
/// since it replaces the only one there is.
///
/// # Errors
///
/// It doesn't open, or the bucket or the temp dir failed; it is as it was then.
async fn reseal_large(backend: &dyn Backend, cipher: &Cipher, key: &str) -> Result<()> {
    let sealed = scratch_file()?;
    let resealed = scratch_file()?;
    backend.get_stream(key, &sealed).await?;
    let mut input = File::open(&sealed).await.context("opening the downloaded object")?;
    let mut output = File::create(&resealed).await.context("opening the scratch file")?;
    cipher.reseal_stream(key, &mut input, &mut output).await?;
    output.shutdown().await.context("writing the object sealed again")?;
    drop(sealed);
    let mut written = File::open(&resealed).await.context("reopening the scratch file")?;
    cipher
        .open_stream_to(key, &mut written, &mut tokio::io::sink())
        .await
        .context("checking the object sealed again")?;
    // Deleted meanwhile: it would come back with nothing to refer to it.
    if stored_size(backend, key).await? == 0 {
        return Ok(());
    }
    backend.put_stream(key, &resealed).await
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
            StepOutcome::Done { changed, .. } => {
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
    let mut large = 0;
    for left in &done.unmigrated {
        // The only reason `apply` has to leave one over its limit.
        if left.step == Step::ResealOlderFormats && stored_size(backend, &left.key).await? > options.max_object_bytes {
            info!(key = left.key, "sealing a large object again");
            match reseal_large(backend, cipher, &left.key).await {
                Ok(()) => large += 1,
                Err(e) => {
                    warn!(key = left.key, error = %without_contents(&e), "a large object is left as an older release stored it");
                    outcome.incomplete += 1;
                }
            }
            continue;
        }
        warn!(
            step = left.step.name(),
            key = left.key,
            reason = why_left(left),
            "left as an older release stored it"
        );
        outcome.incomplete += 1;
    }
    if large > 0 {
        outcome.changed += large;
        parts.push(format!("{} of large objects: {large}", Step::ResealOlderFormats.name()));
    }
    outcome.summary = parts.join(", ");
    Ok(outcome)
}
