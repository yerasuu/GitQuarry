//! Bucket-wide data migrations: the expand ones applied automatically at
//! server startup, the contract ones by `gitquarry migrate --contract` once
//! the previous release is gone (see [Expand and contract](#expand-and-contract)).
//!
//! `s3db::migrate` already versions and rewrites *one collection* — but its
//! transform is synchronous and per-entry, so it can't express a change that
//! spans collections (fold a group's membership *and* write per-repo grants
//! onto the affected users *and* fill an index). That's what lives here:
//! each migration is a plain async pass over whatever it needs, and the
//! bookkeeping is one counter for the whole bucket rather than one per
//! collection.
//!
//! **The counter is a data revision, not a release number.** A stored
//! [`DataVersion::version`] of `N` means "every migration up to and
//! including `N` has been applied to this bucket"; [`CURRENT_DATA_VERSION`]
//! is what this binary knows how to produce. Deriving it from
//! `CARGO_PKG_VERSION` would tie a data shape to a version bump that usually
//! has nothing to do with it, and would have no answer for two releases that
//! both need a migration.
//!
//! **Every migration must be idempotent.** The version is stamped only
//! *after* a pass completes, so a crash (or a second instance starting at
//! the same moment) re-runs it. Each one therefore has to be safe to apply
//! to already-migrated data — in practice: raise, never lower; write index
//! entries that may already exist; skip what's already in the target shape.
//!
//! **A pass that can't finish cleanly does not stamp the version.** A CAS
//! conflict against a concurrent edit leaves the *old* data intact and still
//! working (see [`group_members`]'s own doc comment on why the legacy fields
//! keep granting), so the honest answer is to leave the version alone and
//! let the next startup retry, rather than declare the bucket migrated with
//! entries left behind.
//!
//! # Expand and contract
//!
//! During a rolling update the previous release keeps serving the same
//! bucket after the new one started and stamped its migrations. A migration
//! that changes or removes what that release uses ([`Phase::Contract`]) would
//! then be undone behind the stamp: the old process keeps writing the old
//! shape and nothing runs the pass again. So:
//!
//! - The server at startup and `gitquarry migrate [--apply]` run
//!   [`Step::Rolling`]: the pending migrations up to the first one that
//!   [waits for the contract step](Migration::runs_at_startup), and stop
//!   there. The ones after it wait too, expand ones included, because
//!   migrations are ordered and a later pass may rely on an earlier one.
//!   The server starts anyway and logs what waits ([`awaiting_contract`]).
//! - `gitquarry migrate --contract --apply --previous-release-retired` runs
//!   [`Step::Contract`]: every pending migration, in order. Nothing in the
//!   bucket says which processes are alive, so the flag is the operator's
//!   statement that none of the previous release is left; the command
//!   refuses without it.
//! - A contract migration at or below [`PREVIOUS_RELEASE_REVISION`] runs at
//!   startup like an expand one: the previous release applied it at its own
//!   startup and never writes the shape it removes, so only a release older
//!   than that could undo it, and a rolling update never runs one. That is
//!   also what keeps a fresh bucket from waiting on a contract step for
//!   `group-members`, which has nothing to fold there.
//! - [`DataVersion::version`] keeps its meaning (every migration up to it is
//!   applied), so it stops below the first migration that waits.
//!   `applied` is still only an audit trail. A restore into a bucket in use
//!   keeps the lower revision of the two ([`restore_data_version`]), or it
//!   would mark as done what the live objects still wait for.
//! - A contract migration that only rewrites what earlier releases stored
//!   (`stored-formats`, `token-permissions`) runs at startup on a bucket none of
//!   them ever served, for the same reason: a new instance has nobody to wait
//!   for.
//! - A contract migration that shuts out older readers raises the floor
//!   through [`raise_reader_floor`] before writing the new shape, like any
//!   other writer; a floor above `PREVIOUS_RELEASE_REVISION` is a contract
//!   change in itself, since a previous release that enforces the floor
//!   would refuse to start.
//!
//! `docs/release-compat.md` has the release-level rule this serves.
//!
//! # Reader floor
//!
//! [`DataVersion::version`] says what has been *written into* a bucket; it
//! can't say who is still able to *read* it. Two things break that link:
//! an additive migration that an older binary reads fine (so a newer
//! version number alone is no reason to refuse it), and a new value inside
//! an existing shape — `Visibility::Unlisted` arrived in 0.7.0 without any
//! migration, and a binary that predates it fails to decode the whole
//! `RepoConfig`. [`DataVersion::min_reader`] carries the second fact:
//! the lowest data revision a binary must support to open this bucket.
//!
//! - A binary refuses to open a bucket ([`ensure_readable`]) when
//!   `min_reader > CURRENT_DATA_VERSION`, before it writes anything: the
//!   server at startup, `gitquarry migrate` (dry run included), and every
//!   operator command that writes to the bucket (`backfill-repo-index`,
//!   `repack`, `backup`, `restore`, `publish-gc`, `publish-inverse-backfill`,
//!   `fsck`). A plain `fsck` on a bucket that claims no repo name skips it,
//!   because it then only deletes zero-byte placeholders, and the
//!   `pre-receive-hook` is the server's own binary, already checked when that
//!   server started. The modules open the same bucket on their own and refuse
//!   it the same way at startup (`gitquarry_config::open_module_cipher`).
//! - A bucket whose `version` is ahead of this binary's but whose
//!   `min_reader` is not is *not* refused, only logged: during a rolling
//!   update the previous release keeps running (and may restart) after the
//!   new one applied its additive migrations, and refusing it there would
//!   turn every migration into a stop-the-world one.
//! - The floor is only ever raised ([`raise_reader_floor`], CAS, keeps the
//!   maximum) and never lowered, not even by `gitquarry restore`: a snapshot
//!   carries its own `.conf/data-version.json`, but what was written after it
//!   stays in the bucket, so the higher floor of the two is kept
//!   ([`restore_data_version`]). It is raised lazily, by the write that first
//!   stores a shape older readers can't decode
//!   (`storage::settings::put_repo_config` for an `Unlisted` repo, before
//!   the config itself is written; `storage::remote` before the first pack,
//!   LFS object or release file; `auth::access` before a token is made or
//!   edited in the form 0.8.0 would spoil; whoever asks the tracker for a
//!   question on an issue ([`QUESTION_READER_FLOOR`]), to log time on one or to
//!   estimate its time ([`TIME_READER_FLOOR`]), which it refuses to store below that
//!   floor; `tracker_client` when the tracker
//!   refuses a confidential issue for a floor below
//!   [`CONFIDENTIAL_READER_FLOOR`]; the server at startup if it serves
//!   `[artifacts]`, whose uploads are written by another process), and by migration 3 for such data that
//!   a build of the 0.7.0 cycle wrote before the floor existed. Raising it
//!   for any other reason ends the overlap window with the previous release,
//!   so it belongs to an explicit contract step run once no older process is
//!   left (#302), never to a startup.
//! - An absent field reads as `0`, so a bucket last written by 0.6.1 or
//!   earlier opens exactly as before.
//!
//! Who this protects: only binaries that carry the check, i.e. data
//! revision 3 and later. 0.6.1 and earlier ignore the field (serde skips
//! unknown fields), so they still start on any bucket; a 0.6.x binary on a
//! bucket with an unlisted repo still fails when it decodes that repo's
//! config, as it always did. For those, the floor is information for the
//! operator and the deploy script: `gitquarry migrate` prints it, and
//! rolling back to release R is safe only while R's data revision (table
//! below) is at least the bucket's `min_reader`. Below the floor the only
//! way back is another bucket: a replica or a copy made before the floor was
//! raised and not written to since.
//!
//! Data revisions per release (revision = [`CURRENT_DATA_VERSION`] of that
//! release's binary):
//!
//! | Revision | Releases | What it added |
//! |---|---|---|
//! | 0 | before 0.5.0 | no counter |
//! | 1 | 0.5.0 | migration `group-members` |
//! | 2 | 0.6.0, 0.6.1 | migration `repo-permission-index` |
//! | 3 | 0.7.0, the first release with the reader floor | migration `reader-floor`; enforces `min_reader`; an `Unlisted` write records floor 3 |
//! | 4 | 0.8.0 | migration `stored-formats`; the first sealed stream (pack, LFS object, release file, package) records floor 4 |
//! | 5 | 0.9.0 | migration `token-permissions`; the first API token made or edited, confidential issue, question on an issue, time logged on one or time estimate records floor 5 |

pub mod compat;
pub mod group_members;
pub mod reader_floor;
pub mod repo_permission_index;
pub mod stored_formats;
pub mod token_permissions;

use crate::crypto::Cipher;
use crate::storage::{Backend, Cas};
use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use gitquarry_config::DATA_VERSION;
pub(crate) use gitquarry_config::DATA_VERSION_KEY;
pub use gitquarry_config::{
    CONFIDENTIAL_READER_FLOOR, CURRENT_DATA_VERSION, QUESTION_READER_FLOOR, ReaderFloorError, TIME_READER_FLOOR,
};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{info, warn};

/// The floor recorded when an `Unlisted` repo is stored, which 0.6.1 can't
/// decode. A floor belongs to the shape that needs it and not to the release
/// that writes it, or any write would end the way back to a release that copes
/// with it.
pub const READER_FLOOR: u32 = 3;
const _: () = assert!(READER_FLOOR <= CURRENT_DATA_VERSION);

/// The floor recorded before a sealed stream is stored: s3db 0.7 on binds its
/// chunks to the stream, and the s3db of 0.7.0 refuses one.
pub const STREAM_READER_FLOOR: u32 = 4;
const _: () = assert!(STREAM_READER_FLOOR <= CURRENT_DATA_VERSION);

/// The floor recorded before an access token is stored by permissions or over a
/// namespace: 0.8.0 would write it back without them.
pub const TOKEN_READER_FLOOR: u32 = 5;
const _: () = assert!(TOKEN_READER_FLOOR <= CURRENT_DATA_VERSION);

/// What the bucket needs before it holds whatever an issue may be stored with.
pub(crate) const ISSUE_READER_FLOOR: u32 = if CONFIDENTIAL_READER_FLOOR > TIME_READER_FLOOR {
    CONFIDENTIAL_READER_FLOOR
} else {
    TIME_READER_FLOOR
};

const STORED_FORMATS: u32 = 4;

/// Migrations up to this one have nothing to do on a bucket that
/// [`stored_formats::born_current`] says no release before 0.8.0 wrote to.
const BORN_CURRENT_REVISION: u32 = 4;

/// The data revision of the release before this one (0.7.0), the only one
/// a rolling update runs this binary alongside. Raise it to the previous
/// release's revision when cutting a release. Left behind it is only
/// conservative: an older contract migration waits for the contract step
/// although the startup could have run it. Never set it above that
/// revision, which would apply this release's own contract migrations while
/// the previous one still serves.
pub const PREVIOUS_RELEASE_REVISION: u32 = 3;
const _: () = assert!(PREVIOUS_RELEASE_REVISION <= CURRENT_DATA_VERSION);

/// Bound on the CAS retries of `.conf/data-version.json`. Every conflict means
/// another writer landed first; this many in a row is a bucket under a write
/// storm worth reporting, not one to spin on.
const FLOOR_CAS_ATTEMPTS: usize = 8;

const CONCURRENT_READS: usize = 16;

/// One entry per migration this bucket has applied — an audit trail, not
/// something the runner reads back. [`DataVersion::version`] alone decides
/// what still has to run.
#[derive(Debug, Serialize, Deserialize)]
pub struct AppliedMigration {
    pub version: u32,
    pub name: String,
    /// `storage::audit::format_unix_secs`-formatted, same as every other
    /// stored timestamp in this tree.
    pub at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DataVersion {
    /// Every migration up to and including this number has been applied.
    /// `0` — the default a bucket with no such object reads as — means none
    /// have, which is also correct for a bucket predating this mechanism.
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub applied: Vec<AppliedMigration>,
    /// The lowest data revision that can safely read this bucket; see the
    /// module docs. Absent (any bucket last written by 0.6.1 or earlier)
    /// reads as `0`: no floor.
    #[serde(default)]
    pub min_reader: u32,
}

/// Reads the bucket's data version and refuses it when its reader floor is
/// above [`CURRENT_DATA_VERSION`]. Call it right after deriving the cipher
/// and before any other read or write: everything after it may decode
/// shapes this binary doesn't know.
///
/// Never writes. A bucket whose `version` is ahead of this binary's but whose
/// floor admits it is returned after a warning, not refused (module docs).
///
/// # Errors
///
/// [`ReaderFloorError`] when the floor is above this binary; the backend's
/// or the cipher's error when `.conf/data-version.json` can't be read.
pub async fn ensure_readable(backend: &dyn Backend, cipher: &Cipher) -> Result<DataVersion> {
    let stored = stored_version(backend, cipher).await?;
    ReaderFloorError::check(stored.min_reader)?;
    if stored.version > CURRENT_DATA_VERSION {
        warn!(
            bucket_revision = stored.version,
            binary_revision = CURRENT_DATA_VERSION,
            min_reader = stored.min_reader,
            "bucket was migrated by a newer release; its reader floor still admits this binary"
        );
    }
    Ok(stored)
}

/// Records that the bucket now holds data only binaries at `revision` or
/// later can read. Idempotent and safe against concurrent callers: CAS on
/// `.conf/data-version.json`, keeping the maximum of every raise, never
/// lowering it, and leaving `version`/`applied` as they were.
///
/// Call it *before* the write that stores the new shape, so there is never
/// a moment where that data exists without its floor; a floor raised for a
/// write that then failed is harmless.
///
/// # Errors
///
/// `revision` above [`CURRENT_DATA_VERSION`] (a binary must never record a
/// floor that excludes itself); the backend failing; or
/// `FLOOR_CAS_ATTEMPTS` consecutive CAS conflicts.
pub async fn raise_reader_floor(backend: &dyn Backend, cipher: &Cipher, revision: u32) -> Result<()> {
    if revision > CURRENT_DATA_VERSION {
        anyhow::bail!(
            "refusing to raise the reader floor to {revision}: this binary only reads up to data revision \
             {CURRENT_DATA_VERSION}"
        );
    }
    for _ in 0..FLOOR_CAS_ATTEMPTS {
        let (mut state, etag) = DATA_VERSION.get::<DataVersion>(backend, cipher).await?;
        if state.min_reader >= revision {
            return Ok(());
        }
        let previous = state.min_reader;
        state.min_reader = revision;
        match DATA_VERSION.put(backend, cipher, &state, etag.as_deref()).await? {
            Cas::Ok => {
                info!(previous, min_reader = revision, "raised the bucket's reader floor");
                return Ok(());
            }
            Cas::Conflict => continue,
        }
    }
    anyhow::bail!(
        "couldn't raise the reader floor to {revision}: .conf/data-version.json kept changing concurrently \
         ({FLOOR_CAS_ATTEMPTS} attempts)"
    )
}

/// Merges the data version `held` by a backup into the bucket's, which then holds
/// the objects of both: the higher reader floor of the two, for the objects that
/// raised the live one, and the lower revision with its `applied`, so that every
/// migration that either lacks runs over all of them. A bucket with none is at
/// revision 0.
///
/// # Errors
///
/// The bucket fails, or `.conf/data-version.json` kept changing.
pub(crate) async fn restore_data_version(backend: &dyn Backend, cipher: &Cipher, mut held: DataVersion) -> Result<()> {
    for _ in 0..FLOOR_CAS_ATTEMPTS {
        let (mut live, etag) = DATA_VERSION.get::<DataVersion>(backend, cipher).await?;
        held.min_reader = held.min_reader.max(live.min_reader);
        live.min_reader = held.min_reader;
        let merged = if live.version < held.version { &live } else { &held };
        if DATA_VERSION.put(backend, cipher, merged, etag.as_deref()).await? == Cas::Ok {
            return Ok(());
        }
    }
    anyhow::bail!(
        "couldn't restore .conf/data-version.json: it kept changing concurrently ({FLOOR_CAS_ATTEMPTS} attempts)"
    )
}

/// Whether the release before the one that introduces a migration keeps
/// working on a bucket the migration has run on. Decided by what the
/// migration changes, never by how large it is; see `docs/release-compat.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Additive: the previous release keeps reading and writing correctly
    /// after it, and nothing it writes afterwards undoes it (an index entry,
    /// a field older binaries ignore, a floor that excludes no running
    /// binary).
    Expand,
    /// Changes or removes something the previous release reads or writes,
    /// so a process of that release still serving would either misread the
    /// new shape or keep writing the old one after the migration was stamped
    /// as applied, and nothing would ever run it again.
    Contract,
}

/// A migration's identity. The pass itself is dispatched by version in
/// [`run_one`] rather than stored as a function pointer here: an `async fn`
/// isn't nameable in a `const` slice, and boxing one per entry buys nothing
/// for a list this short.
///
/// `phase` has no default on purpose: every entry of [`MIGRATIONS`] is a
/// struct literal, so a new migration without a classification doesn't
/// compile.
#[derive(Debug)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub phase: Phase,
}

impl Migration {
    /// Whether a server may apply it while a process of the previous
    /// release may still be serving the bucket: an expand migration, or a
    /// contract one that release already applies itself (module docs).
    pub fn runs_at_startup(&self) -> bool {
        self.phase == Phase::Expand || self.version <= PREVIOUS_RELEASE_REVISION
    }
}

/// How many of `pending` (in the order they must run) [`Step::Rolling`]
/// applies: everything before the first migration that doesn't
/// [run at startup](Migration::runs_at_startup).
pub fn rolling_len(pending: &[&Migration]) -> usize {
    pending
        .iter()
        .position(|m| !m.runs_at_startup())
        .unwrap_or(pending.len())
}

/// The command that runs [`Step::Contract`], quoted verbatim by every
/// message that reports migrations waiting for it.
pub const CONTRACT_COMMAND: &str = "gitquarry migrate --contract --apply --previous-release-retired";

/// Which pending migrations a run covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Safe while the previous release still serves: the server's startup
    /// and `gitquarry migrate`. See [`rolling_len`].
    Rolling,
    /// Every pending migration, contract ones included. Only once no
    /// process of the previous release is left; the caller is the one who
    /// knows that (`gitquarry migrate --contract`).
    Contract,
}

/// In ascending version order — the runner applies them in exactly this
/// sequence and stamps after each one, so a partially-migrated bucket
/// resumes at the first version it hasn't reached.
///
/// - `1` `group-members` (0.5.0), [`Phase::Contract`]: folds a group's
///   pre-`Group::members` `owners`/`teams` into its member map, converts a
///   team scoped to some of the group's repos into explicit per-repo grants,
///   and fills the `user-group` index. Contract because it clears the two
///   legacy fields: a 0.4.x process reads its access only from them (so it
///   loses every folded member) and keeps writing them after the stamp.
/// - `2` `repo-permission-index` (0.6.0), [`Phase::Expand`]: indexes every
///   grant already held in `User::repos`, which the admin user page and
///   account creation used to write without the index the repo's permission
///   grid reads. Only adds index entries, which 0.5.x tolerates. A grant
///   0.5.x writes after the stamp lands without its entry again, but access
///   is decided from `User::repos`, so that only hides it from the grid, as
///   it was before; nothing the previous release does goes wrong.
/// - `3` `reader-floor` (0.7.0, the first release with the reader floor),
///   [`Phase::Expand`]: records floor [`READER_FLOOR`] on a bucket that
///   already holds an `Unlisted` repo, which a build of the 0.7.0 cycle
///   wrote without one. 0.6.1 ignores the field and every binary that
///   enforces it is at revision 3 or later, so it shuts out no running
///   process (see [`reader_floor`]).
/// - `4` `stored-formats` (0.8.0), [`Phase::Contract`]: seals again the streams
///   earlier releases stored and gives each tombstone its own key (see
///   [`stored_formats`]). Contract because 0.7.0 can't read a stream sealed
///   again, and would go on writing the older form after the stamp.
/// - `5` `token-permissions` (0.9.0), [`Phase::Contract`]: stores by permissions
///   the API tokens earlier releases stored by scope names (see
///   [`token_permissions`]). Contract because 0.8.0 reads such a token as one
///   that may do nothing, and drops its permissions the next time it is used.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "group-members",
        phase: Phase::Contract,
    },
    Migration {
        version: 2,
        name: "repo-permission-index",
        phase: Phase::Expand,
    },
    Migration {
        version: 3,
        name: "reader-floor",
        phase: Phase::Expand,
    },
    Migration {
        version: 4,
        name: "stored-formats",
        phase: Phase::Contract,
    },
    Migration {
        version: 5,
        name: "token-permissions",
        phase: Phase::Contract,
    },
];

/// What one pass did (or, in [`Mode::Report`], would do). `incomplete` is the
/// count of items the pass couldn't finish — a CAS conflict against a
/// concurrent edit, a record that can't be read, an index entry that can't be
/// written — and is what decides
/// whether the version gets stamped.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Outcome {
    /// Human-readable, one line, for the startup log and the CLI report.
    pub summary: String,
    pub changed: usize,
    pub incomplete: usize,
}

impl Outcome {
    /// Nothing to do — lets a migration answer "already applied" without
    /// inventing a summary string every caller then has to special-case.
    pub fn clean() -> Self {
        Outcome::default()
    }
}

/// Whether a pass writes or only counts. `Report` is what `gitquarry migrate`
/// prints without `--apply`; the startup runner always uses `Apply`.
#[derive(Debug, PartialEq)]
pub enum Mode {
    Report,
    Apply,
}

pub async fn stored_version(backend: &dyn Backend, cipher: &Cipher) -> Result<DataVersion> {
    Ok(DATA_VERSION.get::<DataVersion>(backend, cipher).await?.0)
}

/// The migrations this bucket hasn't reached yet, in the order they must run.
///
/// # Errors
///
/// [`ReaderFloorError`] when the bucket's floor is above this binary, so no
/// migration (or its dry run) ever runs over data this binary can't read.
pub async fn pending(backend: &dyn Backend, cipher: &Cipher) -> Result<Vec<&'static Migration>> {
    let stored = stored_version(backend, cipher).await?;
    ReaderFloorError::check(stored.min_reader)?;
    Ok(MIGRATIONS.iter().filter(|m| m.version > stored.version).collect())
}

/// The pending migrations `step` covers, in order.
async fn pending_for(backend: &dyn Backend, cipher: &Cipher, step: Step) -> Result<Vec<&'static Migration>> {
    let mut pending = pending(backend, cipher).await?;
    if step == Step::Rolling {
        pending.truncate(rolling_len_in(backend, &pending).await?);
    }
    Ok(pending)
}

/// [`rolling_len`] for this bucket: one no earlier release wrote to doesn't
/// wait for a contract step that is only about what those left.
///
/// 0.8.0 creates a bucket as this release does, but its server applies every
/// migration it knows to one it starts on. With none applied, no server of an
/// earlier release has been there.
async fn rolling_len_in(backend: &dyn Backend, pending: &[&Migration]) -> Result<usize> {
    let len = rolling_len(pending);
    match pending.get(len) {
        Some(_) if pending.len() == MIGRATIONS.len() && stored_formats::born_current(backend).await? => {
            Ok(pending.len())
        }
        Some(waiting) if waiting.version <= BORN_CURRENT_REVISION && stored_formats::born_current(backend).await? => {
            let older = pending
                .iter()
                .take_while(|m| m.version <= BORN_CURRENT_REVISION)
                .count();
            Ok(older + rolling_len(&pending[older..]))
        }
        _ => Ok(len),
    }
}

/// The pending migrations [`Step::Rolling`] leaves for the contract step,
/// in order: what the server logs at startup and `gitquarry migrate` reports.
///
/// # Errors
///
/// As [`pending`].
pub async fn awaiting_contract(backend: &dyn Backend, cipher: &Cipher) -> Result<Vec<&'static Migration>> {
    let mut pending = pending(backend, cipher).await?;
    let rolling = rolling_len_in(backend, &pending).await?;
    Ok(pending.split_off(rolling))
}

/// What [`run_pending`] would do for `step`, without writing anything —
/// each covered migration's own report pass.
pub async fn plan(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    step: Step,
) -> Result<Vec<(&'static Migration, Outcome)>> {
    let mut out = Vec::new();
    for migration in pending_for(backend.as_ref(), cipher, step).await? {
        out.push((migration, run_one(backend, cipher, migration, Mode::Report).await?));
    }
    if let Some(migration) = stamped_formats(&out, step) {
        let left = stored_formats::left_behind(backend.as_ref(), cipher).await?;
        out.extend(left.map(|outcome| (migration, outcome)));
    }
    Ok(out)
}

/// Applies the pending migrations `step` covers in order, stamping the
/// version after each one that finishes cleanly. Idempotent per step: a
/// second run finds them stamped and does nothing, except that
/// [`Step::Contract`] runs `stored-formats` again on a bucket that has objects
/// in an older format, as after a restore.
///
/// `Err` only for a real failure (backend unreachable, decrypt failure) —
/// that's a startup-stopping condition, same as a wrong passphrase. A pass
/// that merely couldn't finish every item reports `incomplete > 0`, leaves
/// the version alone and is retried on the next run; the returned outcomes
/// carry that so the caller can say so out loud instead of the operator
/// finding out from a half-migrated page.
pub async fn run_pending(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    step: Step,
) -> Result<Vec<(&'static Migration, Outcome)>> {
    let mut applied = Vec::new();
    for migration in pending_for(backend.as_ref(), cipher, step).await? {
        let outcome = run_one(backend, cipher, migration, Mode::Apply)
            .await
            .with_context(|| format!("data migration {} ({})", migration.version, migration.name))?;
        let incomplete = outcome.incomplete;
        applied.push((migration, outcome));
        if incomplete > 0 {
            // Stopping rather than continuing: migrations are ordered, and
            // running the next one over data the previous one didn't finish
            // reshaping is how a half-migration turns into a wrong one.
            break;
        }
        stamp(backend.as_ref(), cipher, migration).await?;
    }
    if let Some(migration) = stamped_formats(&applied, step)
        && stored_formats::left_behind(backend.as_ref(), cipher).await?.is_some()
    {
        let outcome = stored_formats::run(backend, cipher, Mode::Apply).await?;
        applied.push((migration, outcome));
    }
    Ok(applied)
}

/// `stored-formats`, for a `step` that covers it on a bucket already past it:
/// neither it nor one before it was in what `step` `ran`.
fn stamped_formats(ran: &[(&'static Migration, Outcome)], step: Step) -> Option<&'static Migration> {
    let is_past = ran
        .iter()
        .all(|(migration, _outcome)| migration.version > STORED_FORMATS);
    MIGRATIONS
        .iter()
        .find(|migration| step == Step::Contract && is_past && migration.version == STORED_FORMATS)
}

async fn run_one(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    migration: &Migration,
    mode: Mode,
) -> Result<Outcome> {
    match migration.version {
        1 => group_members::run(backend, cipher, mode).await,
        2 => repo_permission_index::run(backend, cipher, mode).await,
        3 => reader_floor::run(backend, cipher, mode).await,
        4 => stored_formats::run(backend, cipher, mode).await,
        5 => token_permissions::run(backend, cipher, mode).await,
        // Unreachable through `MIGRATIONS`, which is the only source of the
        // versions passed here — but a new entry added without a matching
        // arm would otherwise silently stamp itself as applied.
        other => anyhow::bail!("no such data migration: {other}"),
    }
}

/// Every record of `names`, and how many couldn't be read, each logged. A name
/// deleted since the listing is neither. Unlike `Collection::list_all`, which
/// drops what it can't read: a migration stamped as applied without those
/// records never gets to them.
async fn read_every<T, R>(names: Vec<String>, read: impl Fn(String) -> R) -> (Vec<T>, usize)
where
    R: Future<Output = Result<(Option<T>, Option<String>)>>,
{
    let mut reads = stream::iter(names)
        .map(|name| {
            let record = read(name.clone());
            async move { (name, record.await) }
        })
        .buffered(CONCURRENT_READS);
    let mut records = Vec::new();
    let mut unreadable = 0;
    while let Some((name, record)) = reads.next().await {
        match record {
            Ok((record, _etag)) => records.extend(record),
            Err(e) => {
                warn!(name, error = %without_contents(&e), "a data migration couldn't read this record");
                unreadable += 1;
            }
        }
    }
    (records, unreadable)
}

/// Records `migration` as applied. A CAS conflict means another instance
/// stamped it, or a live server raised the reader floor in the same object:
/// re-read, and keep what it wrote.
async fn stamp(backend: &dyn Backend, cipher: &Cipher, migration: &Migration) -> Result<()> {
    for _ in 0..FLOOR_CAS_ATTEMPTS {
        let (mut state, etag) = DATA_VERSION.get::<DataVersion>(backend, cipher).await?;
        if state.version >= migration.version {
            return Ok(());
        }
        state.version = migration.version;
        state.applied.push(AppliedMigration {
            version: migration.version,
            name: migration.name.to_string(),
            at: crate::storage::audit::format_unix_secs(unix_secs()),
        });
        if DATA_VERSION.put(backend, cipher, &state, etag.as_deref()).await? == Cas::Ok {
            return Ok(());
        }
    }
    anyhow::bail!(
        "couldn't record data migration {} ({}): .conf/data-version.json kept changing concurrently \
         ({FLOOR_CAS_ATTEMPTS} attempts)",
        migration.version,
        migration.name,
    )
}
